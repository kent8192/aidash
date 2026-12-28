use super::*;
use aidash_runner_protocol::{
	PodReceipt,
	task::{
		AllocationHealth, CapacityMetrics, Deleted, EnsurePod, ExpandRequest, ExpandResponse,
		LayerRelease, ObservationPoll, PodEnded, PodLifecycle, PoolRequest, PoolResponse, Prune,
		PruneChunk, Quiesce, Quiescent, Released, SnapshotRequest, StorageCapacity, TaskRequest,
	},
};
use axum::{body::Body, http::request::Parts};
use kube_transport::KubeTransport;
use serde_json::Value;
use std::{path::PathBuf, sync::OnceLock};
use tokio::sync::Mutex;

pub(crate) type Lock = Arc<Mutex<()>>;
#[derive(Clone, Debug)]
pub(crate) enum IsolatedDiskWait {
	BeginWork { reason: String },
	Settling { reason: String },
}
#[derive(Clone, Debug)]
pub(crate) struct ScopedDiskWait {
	pub(crate) submission_id: Option<String>,
	pub(crate) wait: IsolatedDiskWait,
}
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
	/// When an App Pod last ended to make room for another one.
	pub(crate) app_room: Arc<Mutex<Option<tokio::time::Instant>>>,
	pub(crate) scripts: Arc<script::Works>,
	pub(crate) isolated_disk_wait: Arc<std::sync::Mutex<HashMap<Uuid, ScopedDiskWait>>>,
	pub(crate) resolved_image_source: Arc<OnceLock<String>>,
	pub(crate) storage_samples:
		Arc<std::sync::Mutex<HashMap<(Uuid, u64), task_pods::StorageSample>>>,
	pub(crate) observations: Arc<Mutex<task_pods::ObservationState>>,
	/// The newest generation of each Warm Pod row this Runner retired.
	pub(crate) pool_retired: Arc<std::sync::Mutex<HashMap<String, u64>>>,
	/// The Task Pod this controller acts for, once `execution_scope` chose one.
	pub(crate) placement: Option<Value>,
	sessions: Arc<std::sync::Mutex<HashMap<String, std::sync::Weak<Mutex<()>>>>>,
	verified: Arc<tokio::sync::OnceCell<bool>>,
	supervised: Arc<tokio::sync::OnceCell<bool>>,
	commands: Arc<OnceLock<bool>>,
}

/// Whether a start-up check passed. The cause of a failure goes to the log,
/// because the health answer says only that admission is closed (#2698).
fn passed<T, E: std::fmt::Display>(check: &'static str, result: &Result<T, E>) -> bool {
	if let Err(error) = result {
		tracing::error!(
			check,
			error = %format!("{error:#}"),
			"Runner start-up check failed"
		);
	}
	result.is_ok()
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
			app_room: Default::default(),
			scripts: Default::default(),
			isolated_disk_wait: Default::default(),
			resolved_image_source,
			storage_samples: Default::default(),
			observations: Arc::new(Mutex::new(task_pods::ObservationState::new())),
			pool_retired: Default::default(),
			placement: None,
			sessions: Default::default(),
			verified: Default::default(),
			supervised: Default::default(),
			commands: Default::default(),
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
								"probe",
								"image-volume",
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
			match self.probe_image_volume(&name, &probe).await {
				Ok(()) => "imageVolume".to_owned(),
				Err(cause) if requested == "imageVolume" => {
					return Err(cause.context("Kubernetes ImageVolume probe failed"));
				}
				Err(cause) => {
					tracing::warn!(
						cause = %format!("{cause:#}"),
						"Kubernetes ImageVolume probe failed, using the node cache"
					);
					"nodeCache".to_owned()
				}
			}
		} else {
			anyhow::bail!("unknown execution.pods.imageSource: {requested}");
		};
		let _ = self.resolved_image_source.set(resolved.clone());
		Ok(resolved)
	}
	/// Run the probe Pod to its end. It succeeds only where the node can mount an
	/// image as a volume.
	async fn probe_image_volume(
		&self,
		name: &str,
		probe: &k8s_openapi::api::core::v1::Pod,
	) -> anyhow::Result<()> {
		let created = self.kube.create(probe).await?;
		let uid = created.metadata.uid.unwrap_or_default();
		let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(90);
		let ended = loop {
			let status = match self.kube.get(name).await {
				Ok(Some(pod)) => pod.status.unwrap_or_default(),
				Ok(None) => break Err(anyhow::anyhow!("the probe Pod is gone")),
				Err(error) => break Err(error),
			};
			let late = tokio::time::Instant::now() >= deadline;
			match status.phase.as_deref() {
				Some("Succeeded") => break Ok(()),
				phase if late || phase == Some("Failed") => {
					// The container's state holds the runtime's own words.
					let state = status
						.container_statuses
						.and_then(|containers| containers.into_iter().next()?.state);
					break Err(anyhow::anyhow!(
						"the probe Pod is {} with container state {}",
						phase.unwrap_or("Unknown"),
						serde_json::json!(state)
					));
				}
				_ => {}
			}
			tokio::time::sleep(std::time::Duration::from_millis(200)).await;
		};
		let _ = self
			.kube
			.delete(name, &uid, std::time::Duration::from_secs(30))
			.await;
		ended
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
	/// Stand in for the admission proof, which needs a sandbox.
	#[cfg(test)]
	pub(crate) fn admit_for_test(&self) {
		let _ = self.verified.set(true);
	}
	pub async fn initialize(&self) -> anyhow::Result<()> {
		self.index()
			.map_err(|_| anyhow::anyhow!("cannot acquire Runner journal"))?;
		// A missing stop proof is retryable. Supervision starts once even
		// when admission must wait. A failed isolation probe stays final.
		let _ = self
			.verified
			.get_or_try_init(|| async {
				let commands = *self
					.commands
					.get_or_init(|| passed("recover_commands", &self.recover_commands()));
				let image_source =
					passed("resolve_image_source", &self.resolve_image_source().await);
				let retired = self.recover_isolated().await;
				let stopped = passed("recover_isolated", &retired);
				let proven = image_source
					&& stopped && passed("prove_admission", &self.prove_admission().await);
				let supervised = self
					.supervised
					.get_or_init(|| async {
						let external =
							passed("recover_external", &self.recover_external(proven).await);
						commands && external
					})
					.await;
				if !*supervised || !proven {
					tracing::error!(
						image_source,
						supervised = *supervised,
						proven,
						"Admission closed, continuing supervision"
					);
				}
				retired.map(|()| *supervised && proven)
			})
			.await;
		Ok(())
	}
	pub async fn monitor(&self) {
		let recovery = async {
			while self.verified.get().is_none() {
				if let Err(error) = self.initialize().await {
					tracing::warn!(%error, "isolated recovery unavailable");
				}
				tokio::time::sleep(std::time::Duration::from_secs(10)).await;
			}
		};
		tokio::join!(recovery, self.monitor_work());
	}
	async fn monitor_work(&self) {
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
			"app_pods",
		]
		.map(String::from)
		.into(),
	}
}
#[async_trait::async_trait]
impl TaskPodControl for Controller {
	async fn observations(&self, boot: Option<Uuid>, after: u64) -> Reply<ObservationPoll> {
		self.observe(boot, after).await
	}
	async fn expand(&self, request: ExpandRequest) -> Reply<ExpandResponse> {
		self.expand_volume(request).await
	}
	async fn reconcile_pool(&self, request: PoolRequest) -> Reply<PoolResponse> {
		self.pool(request).await
	}
}
#[async_trait::async_trait]
impl TaskLayerControl for Controller {
	async fn ensure(&self, task: Uuid, request: TaskRequest<EnsurePod>) -> Reply<PodReceipt> {
		self.start_task_pod(task, request).await
	}
	async fn stop(&self, task: Uuid, request: TaskRequest<PodLifecycle>) -> Reply<PodEnded> {
		let stopped = self.end_task_pod(task, request, "stopped").await?;
		Ok(PodEnded {
			gone: !stopped,
			stopped,
			deleted: false,
		})
	}
	async fn delete(&self, task: Uuid, request: TaskRequest<PodLifecycle>) -> Reply<PodEnded> {
		let deleted = self.end_task_pod(task, request, "pod_lost").await?;
		Ok(PodEnded {
			gone: !deleted,
			stopped: false,
			deleted,
		})
	}
	async fn quiesce(&self, task: Uuid, request: TaskRequest<Quiesce>) -> Reply<Quiescent> {
		let quiescent = self.quiesce_layer(task, request).await?;
		Ok(Quiescent { quiescent })
	}
	async fn checkpoint(&self, task: Uuid, request: TaskRequest<SnapshotRequest>) -> Reply<Body> {
		self.copy_layer(task, request).await
	}
	async fn release(&self, task: Uuid, request: TaskRequest<LayerRelease>) -> Reply<Released> {
		let released = self.release_layer(task, request).await?;
		Ok(Released {
			released,
			gone: !released,
		})
	}
	async fn prune(&self, task: Uuid, request: TaskRequest<Prune>) -> Reply<bool> {
		self.prune_layer(task, request).await
	}
	async fn prune_chunk(&self, task: Uuid, request: TaskRequest<PruneChunk>) -> Reply<bool> {
		self.stage_prune_chunk(task, request).await
	}
	async fn purge_legacy_space(&self, space: Uuid) -> Reply<Deleted> {
		Controller::purge_legacy_space(self, &space.to_string()).await?;
		Ok(Deleted { deleted: true })
	}
}
#[async_trait::async_trait]
impl BaseBlobControl for Controller {
	async fn blob(&self, space: Uuid, digest: &str, parts: Parts, body: Bytes) -> Reply<Response> {
		self.tus(&parts, body, space, digest).await
	}
}
#[async_trait::async_trait]
impl CapacityControl for Controller {
	async fn storage_capacity(&self) -> Reply<StorageCapacity> {
		self.storage().await
	}
	async fn capacity_metrics(&self) -> Reply<CapacityMetrics> {
		self.capacity().await
	}
	async fn allocations(&self) -> Reply<Vec<AllocationHealth>> {
		self.allocation_health().await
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
					"space-stream",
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
}
