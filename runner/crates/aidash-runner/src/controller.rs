use super::*;
use aidash_runner_protocol::{
	PodReceipt,
	task::{
		AllocationHealth, CapacityMetrics, Deleted, EnsurePod, ExpandRequest, ExpandResponse,
		LayerRelease, ObservationPoll, PackageInventoryResponse, PackagesRequest, PodEnded,
		PodLifecycle, PodRenewed, PodSuspended, PodsRetired, PoolRequest, PoolResponse, Prune,
		PruneChunk, Quiesce, Quiescent, Released, RenewPod, RetirePods, ScratchArchiveFacts,
		ScratchArchiveReadRequest, ScratchArchiveWriteRequest, ScratchArchiveWritten,
		ScratchFingerprint, ScratchFingerprintRequest, SnapshotRequest, StorageCapacity,
		SuspendPod, TaskRequest,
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
	/// Runtime classes that passed the offline package probe in an Execution Pod.
	pub(crate) package_runtimes: Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
	pub(crate) index: Arc<std::sync::Mutex<Option<Arc<allocation::Index>>>>,
	pub(crate) postgres_journal: Option<Arc<crate::journal::postgres::PostgresJournal>>,
	pub(crate) ready_file: Option<PathBuf>,
	pub(crate) external_state: Arc<external_agent::State>,
	pub(crate) external_lock: Lock,
	pub(crate) task_lock: Lock,
	/// The current journal's lock. Task scopes replace the legacy journal
	/// lock with the lock shared by all generations of their Pod row.
	pub(crate) journal_lock: Lock,
	pub(crate) allocation_lock: Lock,
	pub(crate) isolated_lock: Lock,
	pub(crate) scripts: Arc<script::Works>,
	/// What each running shell command has printed so far, by its operation.
	pub(crate) printed: Arc<std::sync::Mutex<HashMap<String, Vec<u8>>>>,
	pub(crate) isolated_disk_wait: Arc<std::sync::Mutex<HashMap<Uuid, ScopedDiskWait>>>,
	pub(crate) resolved_image_source: Arc<OnceLock<String>>,
	pub(crate) storage_samples:
		Arc<std::sync::Mutex<HashMap<(Uuid, u64), task_pods::StorageSample>>>,
	pub(crate) observations: Arc<Mutex<task_pods::ObservationState>>,
	/// The newest generation of each Warm Pod row this Runner retired.
	pub(crate) pool_retired: Arc<std::sync::Mutex<HashMap<String, u64>>>,
	/// The Task Pod this controller acts for, once `execution_scope` chose one.
	pub(crate) placement: Option<Value>,
	pub(crate) read_deadline: Option<u64>,
	sessions: Arc<std::sync::Mutex<HashMap<String, std::sync::Weak<Mutex<()>>>>>,
	verified: Arc<std::sync::Mutex<Option<bool>>>,
	supervised: Arc<std::sync::Mutex<Option<bool>>>,
	commands: Arc<std::sync::Mutex<Option<bool>>>,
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
			package_runtimes: Default::default(),
			index: Default::default(),
			postgres_journal: None,
			ready_file: std::env::var_os("AIDASH_RUNNER_READY_FILE")
				.filter(|v| !v.is_empty())
				.map(PathBuf::from),
			external_state: Default::default(),
			external_lock: Default::default(),
			task_lock: Default::default(),
			journal_lock: Default::default(),
			allocation_lock: Default::default(),
			isolated_lock: Default::default(),
			scripts: Default::default(),
			printed: Default::default(),
			isolated_disk_wait: Default::default(),
			resolved_image_source,
			storage_samples: Default::default(),
			observations: Arc::new(Mutex::new(task_pods::ObservationState::new())),
			pool_retired: Default::default(),
			placement: None,
			read_deadline: None,
			sessions: Default::default(),
			verified: Default::default(),
			supervised: Default::default(),
			commands: Default::default(),
		}
	}

	/// Attach the PostgreSQL-backed journal and Active-Standby leader lease
	/// (ADR 0278).
	pub fn with_postgres_journal(
		mut self,
		postgres: Arc<crate::journal::postgres::PostgresJournal>,
	) -> Self {
		crate::journal::register_postgres(&self.global_root, &postgres);
		self.postgres_journal = Some(postgres);
		self
	}

	pub fn is_leader_active(&self) -> bool {
		self.postgres_journal
			.as_ref()
			.is_none_or(|pg| pg.is_leader())
	}

	/// Whether this replica may serve non-health requests. With a PostgreSQL
	/// journal, requires the journal to be pinned to the currently held lease
	/// epoch (single source of truth; set only after hydration, index reset,
	/// and recovery reset complete).
	pub fn is_serving_active(&self) -> bool {
		match &self.postgres_journal {
			None => true,
			Some(pg) => {
				let pinned = pg.pinned_epoch();
				pinned.is_some() && pg.fencing_epoch() == pinned
			}
		}
	}

	fn serving_epoch(&self) -> Option<u64> {
		self.postgres_journal
			.as_ref()
			.and_then(|pg| pg.pinned_epoch())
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
			let sandbox = runtime::configured(&self.config).map_err(anyhow::Error::msg)?;
			let runtime = sandbox.class(false).map_err(anyhow::Error::msg)?;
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
	/// Use the same weak registry as sessions. No registry guard crosses an await.
	pub(crate) fn pod_lock(&self, pod_id: &str) -> Reply<Lock> {
		self.session_lock(format!("pod:{pod_id}"))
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
		self.is_serving_active() && self.verified.lock().ok().and_then(|v| *v) == Some(true)
	}
	/// Stand in for the admission proof, which needs a sandbox.
	#[cfg(test)]
	pub(crate) fn admit_for_test(&self) {
		if let Ok(mut v) = self.verified.lock() {
			*v = Some(true);
		}
	}

	fn is_verified_set(&self) -> bool {
		self.verified.lock().ok().is_some_and(|v| v.is_some())
	}

	/// Clear epoch-scoped recovery state so regaining leadership re-runs command,
	/// isolated-job, and external-agent recovery against the freshly hydrated
	/// journal (ADR 0278).
	fn reset_recovery_state(&self) {
		if let Ok(mut v) = self.verified.lock() {
			*v = None;
		}
		if let Ok(mut s) = self.supervised.lock() {
			*s = None;
		}
		if let Ok(mut c) = self.commands.lock() {
			*c = None;
		}
	}

	async fn activate_leader(&self) -> anyhow::Result<()> {
		self.index()
			.map_err(|_| anyhow::anyhow!("cannot acquire Runner journal"))?;
		// A missing stop proof is retryable. Supervision starts once per
		// leadership epoch even when admission must wait. A failed isolation
		// probe stays final for that epoch.
		let already_verified = self.verified.lock().ok().and_then(|v| *v);
		if already_verified.is_none() {
			let commands = match self.commands.lock().ok().and_then(|v| *v) {
				Some(val) => val,
				None => {
					let val = passed("recover_commands", &self.recover_commands());
					if let Ok(mut c) = self.commands.lock() {
						*c = Some(val);
					}
					val
				}
			};
			let image_source = passed("resolve_image_source", &self.resolve_image_source().await);
			let retired = self.recover_isolated().await;
			let stopped = passed("recover_isolated", &retired);
			let proven =
				image_source && stopped && passed("prove_admission", &self.prove_admission().await);
			let supervised = match self.supervised.lock().ok().and_then(|v| *v) {
				Some(val) => val,
				None => {
					let external = passed("recover_external", &self.recover_external(proven).await);
					let val = commands && external;
					if let Ok(mut s) = self.supervised.lock() {
						*s = Some(val);
					}
					val
				}
			};
			if !supervised || !proven {
				tracing::error!(
					image_source,
					supervised,
					proven,
					"Admission closed, continuing supervision"
				);
			}
			if let Ok(()) = retired
				&& let Ok(mut v) = self.verified.lock()
			{
				*v = Some(supervised && proven);
			}
		}
		self.recover_finalized_allocations().await;
		Ok(())
	}

	fn set_leader_ready(&self, ready: bool) {
		let Some(path) = &self.ready_file else {
			return;
		};
		if ready {
			if let Some(parent) = path.parent() {
				let _ = std::fs::create_dir_all(parent);
			}
			if let Err(err) = std::fs::write(path, b"ready\n") {
				tracing::warn!(%err, path = %path.display(), "failed to write Runner readiness marker");
			}
		} else if let Err(err) = std::fs::remove_file(path)
			&& err.kind() != std::io::ErrorKind::NotFound
		{
			tracing::warn!(%err, path = %path.display(), "failed to remove Runner readiness marker");
		}
		self.patch_leader_label(ready);
	}

	fn patch_leader_label(&self, leader: bool) {
		let Some((pod_name, namespace)) = leader_label_target() else {
			return;
		};
		let role = if leader { "leader" } else { "standby" };
		tokio::spawn(async move {
			let _ = apply_leader_label(&pod_name, &namespace, role).await;
		});
	}

	async fn patch_leader_label_now(&self, leader: bool) -> bool {
		let Some((pod_name, namespace)) = leader_label_target() else {
			return true;
		};
		let role = if leader { "leader" } else { "standby" };
		apply_leader_label(&pod_name, &namespace, role).await
	}

	pub async fn initialize(&self) -> anyhow::Result<()> {
		self.set_leader_ready(false);
		if self.postgres_journal.is_some() {
			// Run initial lease acquisition, hydration, and activation inside
			// monitor_with_postgres() under the concurrent lease renewal loop so
			// slow startup probes cannot outlive the 15s lease TTL.
			return Ok(());
		}
		self.activate_leader().await?;
		self.set_leader_ready(true);
		Ok(())
	}

	pub async fn monitor(&self) -> anyhow::Result<()> {
		if let Some(pg) = &self.postgres_journal {
			return self.monitor_with_postgres(pg).await;
		}
		let recovery = async {
			while !self.is_verified_set() {
				if let Err(error) = self.initialize().await {
					tracing::warn!(%error, "isolated recovery unavailable");
				}
				tokio::time::sleep(std::time::Duration::from_secs(10)).await;
			}
		};
		tokio::join!(recovery, self.monitor_work(), self.revoke_expired());
		Ok(())
	}

	async fn monitor_with_postgres(
		&self,
		pg: &Arc<crate::journal::postgres::PostgresJournal>,
	) -> anyhow::Result<()> {
		self.monitor_with_postgres_interval(pg, std::time::Duration::from_secs(3))
			.await
	}

	async fn monitor_with_postgres_interval(
		&self,
		pg: &Arc<crate::journal::postgres::PostgresJournal>,
		renew_interval: std::time::Duration,
	) -> anyhow::Result<()> {
		// Run leader lease renewal independently of activation and supervision so
		// long Pod operations cannot starve lease heartbeats (ADR 0278).
		let initial = pg.fencing_epoch();
		let (leader_tx, mut leader_rx) = tokio::sync::watch::channel::<Option<u64>>(initial);
		let renew_pg = pg.clone();
		let renew_self = self.clone();
		let renewal = async move {
			let mut hydrated_once = initial.is_some();
			let step_down = |hydrated_once: &mut bool| {
				*hydrated_once = false;
				renew_self.set_leader_ready(false);
				leader_tx.send_if_modified(|cur| {
					if cur.is_none() {
						false
					} else {
						*cur = None;
						true
					}
				});
			};
			// Keep any stalled blocking renewal handle alive so we never spawn
			// a second concurrent renewal while one DB call is still hanging.
			let mut in_flight: Option<
				tokio::task::JoinHandle<
					std::io::Result<crate::journal::postgres::LeaseAcquisition>,
				>,
			> = None;
			let mut next_tick = tokio::time::Instant::now();
			let expiry_sleep = |pg: &crate::journal::postgres::PostgresJournal| {
				// A published leader without a local lease was fenced: wake at
				// once. Otherwise look again every interval, because a fence can
				// drop the lease long before the expiry read here.
				let deadline = leader_tx.borrow().is_some().then(|| {
					let now = tokio::time::Instant::now();
					pg.lease_expires_at().map_or(now, |expiry| {
						tokio::time::Instant::from_std(expiry).min(now + renew_interval)
					})
				});
				async move {
					match deadline {
						Some(deadline) => tokio::time::sleep_until(deadline).await,
						None => std::future::pending::<()>().await,
					}
				}
			};
			loop {
				if let Some(pending) = in_flight.as_mut() {
					tokio::select! {
						result = pending => {
							in_flight = None;
							match result {
								Ok(Ok(lease)) if lease.acquired => {
									if lease.newly_acquired || !hydrated_once {
										hydrated_once = true;
										tracing::info!(
											epoch = lease.epoch,
											instance = %lease.runner_instance,
											"aidash-runner acquired leader lease"
										);
									}
									// Only notify the supervisor when leadership actually transitions
									// so steady-state renewals never cancel in-flight supervision ticks.
									let next = Some(lease.epoch);
									leader_tx.send_if_modified(|cur| {
										if *cur == next {
											false
										} else {
											*cur = next;
											true
										}
									});
								}
								Ok(Ok(_)) => {
									// The database explicitly reported someone else holds the lease
									// or the epoch was fenced.
									step_down(&mut hydrated_once);
								}
								Ok(Err(err)) => {
									// Keep retrying while the local lease window is still valid so a
									// single transient DB error never terminates an active leader.
									if let Some(epoch) = renew_pg.fencing_epoch() {
										tracing::warn!(%err, epoch, "runner leader lease renewal failed; retrying within lease window");
									} else {
										tracing::warn!(%err, "runner leader lease renewal failed and local lease window expired; stepping down");
										step_down(&mut hydrated_once);
									}
								}
								Err(err) => {
									if let Some(epoch) = renew_pg.fencing_epoch() {
										tracing::warn!(%err, epoch, "runner leader lease renewal task failed; retrying within lease window");
									} else {
										tracing::warn!(%err, "runner leader lease renewal task failed and local lease window expired; stepping down");
										step_down(&mut hydrated_once);
									}
								}
							}
							next_tick = tokio::time::Instant::now() + renew_interval;
						}
						() = expiry_sleep(&renew_pg) => {
							if renew_pg.fencing_epoch().is_none() {
								tracing::warn!("runner leader lease expired while renewal was stalled; stepping down");
								step_down(&mut hydrated_once);
							} else {
								tokio::time::sleep(std::time::Duration::from_millis(1)).await;
							}
						}
					}
				} else {
					tokio::select! {
						() = tokio::time::sleep_until(next_tick) => {
							let pg_call = renew_pg.clone();
							in_flight = Some(tokio::task::spawn_blocking(move || pg_call.acquire_or_renew_lease()));
						}
						() = expiry_sleep(&renew_pg) => {
							if renew_pg.fencing_epoch().is_none() {
								tracing::warn!("runner leader lease expired; stepping down");
								step_down(&mut hydrated_once);
							} else {
								tokio::time::sleep(std::time::Duration::from_millis(1)).await;
							}
						}
					}
				}
			}
		};
		let supervise = async move {
			use std::sync::atomic::{AtomicU8, Ordering};
			const LABEL_UNKNOWN: u8 = 0;
			const LABEL_STANDBY: u8 = 1;
			const LABEL_LEADER: u8 = 2;
			let last_label = AtomicU8::new(LABEL_UNKNOWN);
			let mut active_epoch: Option<u64> = None;
			// Held outside `tokio::select!` so leadership loss during hydration
			// never drops a running `spawn_blocking` hydrator before it exits.
			let mut in_flight_hydrator: Option<tokio::task::JoinHandle<std::io::Result<()>>> = None;
			loop {
				let current = *leader_rx.borrow_and_update();
				// Once this process has started serving an epoch, it must exit on
				// lease loss or epoch change so Kubernetes restarts it cleanly
				// with no surviving detached tasks from the old epoch (ADR 0278).
				if let Some(served_epoch) = self.serving_epoch()
					&& current != Some(served_epoch)
				{
					self.set_leader_ready(false);
					last_label.store(LABEL_UNKNOWN, Ordering::Relaxed);
					let _ = tokio::time::timeout(
						std::time::Duration::from_secs(2),
						self.patch_leader_label_now(false),
					)
					.await;
					return Err(lease_lost_error(served_epoch));
				}
				let Some(epoch) = current else {
					self.set_leader_ready(false);
					last_label.store(LABEL_UNKNOWN, Ordering::Relaxed);
					active_epoch = None;
					if self.patch_leader_label_now(false).await {
						last_label.store(LABEL_STANDBY, Ordering::Relaxed);
					}
					join_in_flight_hydrator(&mut in_flight_hydrator).await;
					if tokio::time::timeout(std::time::Duration::from_secs(5), leader_rx.changed())
						.await
						.is_ok_and(|res| res.is_err())
					{
						break;
					}
					continue;
				};
				if active_epoch != Some(epoch) {
					self.set_leader_ready(false);
					last_label.store(LABEL_UNKNOWN, Ordering::Relaxed);
					// Wait for any previous epoch's hydrator to exit before touching
					// `global_root`, resetting the index, or spawning a new hydrator.
					join_in_flight_hydrator(&mut in_flight_hydrator).await;
					if *leader_rx.borrow_and_update() != Some(epoch) {
						active_epoch = None;
						continue;
					}
					let hydrate_pg = pg.clone();
					let hydrate_root = self.global_root.clone();
					let hydrated = await_hydrator_for_epoch(
						&mut in_flight_hydrator,
						&mut leader_rx,
						epoch,
						move || hydrate_pg.hydrate_into(&hydrate_root),
					)
					.await;
					match hydrated {
						HydrationWait::Completed(Ok(Ok(()))) => {}
						HydrationWait::Completed(Ok(Err(err))) => {
							tracing::warn!(%err, "runner journal hydration failed; stepping down");
							pg.release_lease();
							self.set_leader_ready(false);
							last_label.store(LABEL_UNKNOWN, Ordering::Relaxed);
							active_epoch = None;
							if leader_rx.changed().await.is_err() {
								break;
							}
							continue;
						}
						HydrationWait::Completed(Err(err)) => {
							tracing::warn!(%err, "runner journal hydration task failed; stepping down");
							pg.release_lease();
							self.set_leader_ready(false);
							last_label.store(LABEL_UNKNOWN, Ordering::Relaxed);
							active_epoch = None;
							if leader_rx.changed().await.is_err() {
								break;
							}
							continue;
						}
						HydrationWait::EpochChanged => {
							self.set_leader_ready(false);
							last_label.store(LABEL_UNKNOWN, Ordering::Relaxed);
							active_epoch = None;
							continue;
						}
						HydrationWait::ChannelClosed => {
							self.set_leader_ready(false);
							last_label.store(LABEL_UNKNOWN, Ordering::Relaxed);
							join_in_flight_hydrator(&mut in_flight_hydrator).await;
							break;
						}
					}
					self.reset_index();
					self.reset_recovery_state();
					// Pin the journal to this epoch only after hydration completed
					// AND both the allocation index and recovery state were reset.
					// If the lease was already lost, retry in place before serving.
					if !pg.pin_serving_epoch(epoch) {
						self.set_leader_ready(false);
						last_label.store(LABEL_UNKNOWN, Ordering::Relaxed);
						active_epoch = None;
						continue;
					}
					active_epoch = Some(epoch);
				}
				let work = async {
					self.activate_leader().await?;
					self.set_leader_ready(true);
					last_label.store(LABEL_UNKNOWN, Ordering::Relaxed);
					// Retry incomplete recovery (for example, a transient Kubernetes
					// listing or Pod-stop error during recover_isolated) within the
					// current leadership epoch while keeping supervision active.
					let recovery = async {
						while !self.is_verified_set() {
							tokio::time::sleep(std::time::Duration::from_secs(10)).await;
							if let Err(err) = self.activate_leader().await {
								tracing::warn!(%err, "incomplete runner recovery retry failed");
							}
						}
					};
					let monitor_loop = async {
						let mut interval = tokio::time::interval(std::time::Duration::from_secs(5));
						interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
						loop {
							interval.tick().await;
							// Reconcile the Pod's leader label until Kubernetes accepts it so
							// transient API failures never strand the Runner Service without
							// a selected leader endpoint.
							if last_label.load(Ordering::Relaxed) != LABEL_LEADER
								&& self.patch_leader_label_now(true).await
							{
								last_label.store(LABEL_LEADER, Ordering::Relaxed);
							}
							tokio::join!(
								self.monitor_tasks(),
								self.observe_allocations(),
								self.sample_storage()
							);
						}
					};
					// The first tick is immediate, so a new leader also reclaims what
					// its predecessor could not delete.
					let output_gc = async {
						let mut interval =
							tokio::time::interval(std::time::Duration::from_secs(60));
						interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
						loop {
							interval.tick().await;
							self.gc_isolated_outputs().await;
						}
					};
					tokio::join!(recovery, monitor_loop, output_gc, self.revoke_expired());
					Ok::<(), anyhow::Error>(())
				};
				tokio::select! {
					res = work => {
						if let Err(err) = res {
							tracing::warn!(%err, epoch, "runner leader activation failed; releasing lease and exiting");
							self.set_leader_ready(false);
							last_label.store(LABEL_UNKNOWN, Ordering::Relaxed);
							let _ = tokio::time::timeout(
								std::time::Duration::from_secs(2),
								self.patch_leader_label_now(false),
							)
							.await;
							pg.release_lease();
							return Err(err.context(format!(
								"Runner leader activation failed for epoch {epoch}; exiting so another replica can take over"
							)));
						}
						break;
					}
					changed = leader_rx.changed() => {
						if changed.is_err() {
							self.set_leader_ready(false);
							last_label.store(LABEL_UNKNOWN, Ordering::Relaxed);
							break;
						}
						let next = *leader_rx.borrow();
						if next != Some(epoch) {
							self.set_leader_ready(false);
							last_label.store(LABEL_UNKNOWN, Ordering::Relaxed);
							let _ = tokio::time::timeout(
								std::time::Duration::from_secs(2),
								self.patch_leader_label_now(false),
							)
							.await;
							return Err(lease_lost_error(epoch));
						}
					}
				}
			}
			Ok(())
		};
		// A task of its own (aborted on drop): supervision writes the journal
		// synchronously, and a stalled write must not stop expiry from being seen.
		let mut renewal_task = tokio::task::JoinSet::<()>::new();
		renewal_task.spawn(renewal);
		tokio::select! {
			ended = renewal_task.join_next() => match ended {
				Some(Err(err)) => Err(anyhow::anyhow!("Runner lease renewal task failed: {err}")),
				_ => Ok(()),
			},
			res = supervise => res,
		}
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

fn leader_label_target() -> Option<(String, String)> {
	let pod_name = std::env::var("AIDASH_RUNNER_POD_NAME")
		.ok()
		.filter(|v| !v.is_empty())?;
	let namespace = std::env::var("AIDASH_RUNNER_POD_NAMESPACE")
		.ok()
		.filter(|v| !v.is_empty())?;
	Some((pod_name, namespace))
}

async fn apply_leader_label(pod_name: &str, namespace: &str, role: &str) -> bool {
	let client = match kube::Client::try_default().await {
		Ok(client) => client,
		Err(err) => {
			tracing::warn!(%err, pod = %pod_name, role, "failed to create Kubernetes client for Runner leader label");
			return false;
		}
	};
	let pods: kube::Api<k8s_openapi::api::core::v1::Pod> = kube::Api::namespaced(client, namespace);
	let patch = kube::api::Patch::Merge(serde_json::json!({
		"metadata": { "labels": { "aidash.run/runner-role": role } }
	}));
	match pods
		.patch(pod_name, &kube::api::PatchParams::default(), &patch)
		.await
	{
		Ok(_) => true,
		Err(err) => {
			tracing::warn!(%err, pod = %pod_name, role, "failed to update Runner leader label");
			false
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
	async fn suspend(&self, task: Uuid, request: TaskRequest<SuspendPod>) -> Reply<PodSuspended> {
		self.suspend_task_pod(task, request).await
	}
	async fn renew(&self, task: Uuid, request: TaskRequest<RenewPod>) -> Reply<PodRenewed> {
		self.renew_task_pod(task, request).await
	}
	async fn stop(&self, task: Uuid, request: TaskRequest<PodLifecycle>) -> Reply<PodEnded> {
		let stopped = self.end_task_pod(task, request).await?;
		Ok(PodEnded {
			gone: !stopped,
			stopped,
			deleted: false,
		})
	}
	async fn delete(&self, task: Uuid, request: TaskRequest<PodLifecycle>) -> Reply<PodEnded> {
		let deleted = self.end_task_pod(task, request).await?;
		Ok(PodEnded {
			gone: !deleted,
			stopped: false,
			deleted,
		})
	}
	async fn retire(&self, task: Uuid, request: TaskRequest<RetirePods>) -> Reply<PodsRetired> {
		let stopped = self.retire_task_pods(task, request).await?;
		Ok(PodsRetired { stopped })
	}
	async fn quiesce(&self, task: Uuid, request: TaskRequest<Quiesce>) -> Reply<Quiescent> {
		let quiescent = self.quiesce_layer(task, request).await?;
		Ok(Quiescent { quiescent })
	}
	async fn checkpoint(&self, task: Uuid, request: TaskRequest<SnapshotRequest>) -> Reply<Body> {
		self.copy_layer(task, request).await
	}
	async fn scratch_fingerprint(
		&self,
		task: Uuid,
		call: TaskRequest<ScratchFingerprintRequest>,
	) -> Reply<ScratchFingerprint> {
		let (at, request) = self.bind(task, call, task_pods::Gate::Read).await?;
		at.scratch_fingerprint(request.quota_bytes).await
	}
	async fn scratch_archive(
		&self,
		task: Uuid,
		call: TaskRequest<ScratchArchiveReadRequest>,
	) -> Reply<(ScratchArchiveFacts, Body)> {
		let (at, request) = self.bind(task, call, task_pods::Gate::Read).await?;
		at.scratch_archive(request.quota_bytes).await
	}
	async fn scratch_restore(
		&self,
		task: Uuid,
		call: TaskRequest<ScratchArchiveWriteRequest>,
		body: Body,
	) -> Reply<ScratchArchiveWritten> {
		let expires = call.lease_expires_at;
		let (at, request) = self.bind(task, call, task_pods::Gate::Placement).await?;
		at.scratch_restore(request, expires, body).await
	}
	async fn packages(
		&self,
		task: Uuid,
		call: TaskRequest<PackagesRequest>,
	) -> Reply<PackageInventoryResponse> {
		let (at, _) = self.bind(task, call, task_pods::Gate::Read).await?;
		at.packages().await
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
	fn is_leader(&self) -> bool {
		self.is_leader_active()
	}
	fn is_serving(&self) -> bool {
		self.is_serving_active()
	}
	async fn health(&self) -> Reply<RunnerHealth> {
		let instance = if self.is_serving_active() {
			self.index()?.instance
		} else {
			self.postgres_journal
				.as_ref()
				.and_then(|pg| pg.runner_instance())
				.unwrap_or_else(Uuid::nil)
		};
		Ok(RunnerHealth {
			protocol: "aidash-runner/1".into(),
			runtime_class: self.config["runtime_class"]
				.as_str()
				.unwrap_or("runsc")
				.into(),
			image: self.config["image"].as_str().unwrap_or_default().into(),
			maximum_seconds: self.config["maximum_seconds"].as_u64().unwrap_or(60),
			instance,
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
					"packages",
					"scratch-archive",
					"scratch-fingerprint",
					"scratch-restore",
					"terminate-all",
					"rebind-task",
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

fn lease_lost_error(served_epoch: u64) -> anyhow::Error {
	anyhow::anyhow!(
		"Runner leader lease lost after serving epoch {served_epoch}; exiting for clean restart"
	)
}

enum HydrationWait {
	Completed(Result<std::io::Result<()>, tokio::task::JoinError>),
	EpochChanged,
	ChannelClosed,
}

/// Wait for any in-flight `spawn_blocking` hydrator to exit before touching
/// `global_root` or starting another epoch's hydration.
async fn join_in_flight_hydrator(slot: &mut Option<tokio::task::JoinHandle<std::io::Result<()>>>) {
	if let Some(handle) = slot.take() {
		let _ = handle.await;
	}
}

/// Spawn blocking hydration into `slot` (after joining any prior handle) and
/// poll it alongside `leader_rx`. On leadership change the `JoinHandle` stays
/// stored in `slot` instead of being dropped so the next iteration joins it.
async fn await_hydrator_for_epoch<F>(
	slot: &mut Option<tokio::task::JoinHandle<std::io::Result<()>>>,
	leader_rx: &mut tokio::sync::watch::Receiver<Option<u64>>,
	epoch: u64,
	f: F,
) -> HydrationWait
where
	F: FnOnce() -> std::io::Result<()> + Send + 'static,
{
	join_in_flight_hydrator(slot).await;
	*slot = Some(tokio::task::spawn_blocking(f));
	loop {
		let handle = slot.as_mut().expect("hydrator handle stored above");
		tokio::select! {
			res = handle => {
				*slot = None;
				return HydrationWait::Completed(res);
			}
			changed = leader_rx.changed() => {
				if changed.is_err() {
					return HydrationWait::ChannelClosed;
				}
				if *leader_rx.borrow() != Some(epoch) {
					return HydrationWait::EpochChanged;
				}
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use super::{HydrationWait, await_hydrator_for_epoch};
	use std::sync::{
		Arc,
		atomic::{AtomicBool, AtomicUsize, Ordering},
	};
	use std::time::{Duration, Instant};

	/// Mirrors `monitor_with_postgres`'s `tokio::join!(renewal, supervise)` shape:
	/// offloading blocking hydration onto `spawn_blocking` must let renewal keep
	/// extending a short lease TTL while hydration runs longer than the TTL, and
	/// must still abort when renewal actually reports epoch loss.
	#[tokio::test]
	async fn spawn_blocking_hydration_allows_concurrent_lease_renewal_and_aborts_on_loss() {
		// Case 1: hydration lasts 150ms (> 80ms lease TTL); renewal ticks every 25ms.
		let expires_at = Arc::new(std::sync::Mutex::new(
			Instant::now() + Duration::from_millis(80),
		));
		let renewals = Arc::new(AtomicUsize::new(0));
		let done = Arc::new(AtomicBool::new(false));
		let (lost_tx, lost_rx) = tokio::sync::watch::channel(false);

		let renew_exp = expires_at.clone();
		let renew_cnt = renewals.clone();
		let renew_done = done.clone();
		let renewal = async move {
			let mut interval = tokio::time::interval(Duration::from_millis(25));
			interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
			while !renew_done.load(Ordering::Acquire) {
				interval.tick().await;
				let mut exp = renew_exp.lock().unwrap();
				if Instant::now() < *exp {
					*exp = Instant::now() + Duration::from_millis(80);
					renew_cnt.fetch_add(1, Ordering::Relaxed);
				} else {
					let _ = lost_tx.send(true);
					break;
				}
			}
		};
		let hyd_exp = expires_at.clone();
		let hyd_done = done.clone();
		let supervise = async move {
			let res = tokio::task::spawn_blocking(move || {
				for _ in 0..6 {
					std::thread::sleep(Duration::from_millis(25));
					if Instant::now() >= *hyd_exp.lock().unwrap() {
						return Err("lease expired");
					}
				}
				Ok(())
			})
			.await
			.unwrap();
			hyd_done.store(true, Ordering::Release);
			res
		};
		let (_, hyd_res) = tokio::join!(renewal, supervise);
		assert!(hyd_res.is_ok(), "hydration should survive >TTL via renewal");
		assert!(renewals.load(Ordering::Relaxed) >= 3);
		assert!(!*lost_rx.borrow());

		// Case 2: renewal fails mid-hydration -> hydration aborts on expiry.
		let expires_at2 = Arc::new(std::sync::Mutex::new(
			Instant::now() + Duration::from_millis(45),
		));
		let hyd_exp2 = expires_at2.clone();
		let res2 = tokio::task::spawn_blocking(move || {
			for _ in 0..6 {
				std::thread::sleep(Duration::from_millis(25));
				if Instant::now() >= *hyd_exp2.lock().unwrap() {
					return Err("lease expired");
				}
			}
			Ok(())
		})
		.await
		.unwrap();
		assert_eq!(res2, Err("lease expired"));
	}

	/// Deterministic (channels/barriers only, no sleeps): when leadership shifts
	/// *during hydration* (before `serving_epoch` is set and the replica may
	/// retry in place), the old `spawn_blocking` hydrator handle is retained and
	/// joined to completion before the new epoch's hydrator can write to the
	/// mirror, and the old hydrator aborts without overwriting the new mirror.
	#[tokio::test]
	async fn old_hydrator_is_joined_before_new_epoch_hydrates() {
		let dir = tempfile::tempdir().unwrap();
		let mirror = dir.path().join("record.json");
		let current_epoch = Arc::new(std::sync::Mutex::new(Some(1u64)));
		let (leader_tx, mut leader_rx) = tokio::sync::watch::channel(Some(1u64));
		let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
		let (release_tx, release_rx) = std::sync::mpsc::sync_channel::<()>(1);
		let events = Arc::new(std::sync::Mutex::new(Vec::<&'static str>::new()));

		let mut in_flight = None;
		let old_epoch = current_epoch.clone();
		let old_events = events.clone();
		let old_mirror = mirror.clone();
		let old_wait = tokio::spawn(async move {
			let wait = await_hydrator_for_epoch(&mut in_flight, &mut leader_rx, 1, move || {
				old_events.lock().unwrap().push("old-entered");
				let _ = entered_tx.send(());
				release_rx.recv().unwrap();
				// Simulate the per-row epoch check running against the captured epoch.
				if *old_epoch.lock().unwrap() != Some(1) {
					old_events.lock().unwrap().push("old-aborted");
					return Err(std::io::Error::other("fencing epoch changed"));
				}
				std::fs::write(&old_mirror, b"stale-epoch-1")?;
				Ok(())
			})
			.await;
			(wait, in_flight, leader_rx)
		});

		entered_rx.await.unwrap();
		// Leadership leaves epoch 1, enters standby, then reacquires as epoch 2.
		*current_epoch.lock().unwrap() = None;
		leader_tx.send(None).unwrap();
		let (wait, mut in_flight, mut leader_rx) = old_wait.await.unwrap();
		assert!(matches!(wait, HydrationWait::EpochChanged));
		assert!(
			in_flight.is_some(),
			"old hydrator JoinHandle must be preserved, not dropped"
		);

		*current_epoch.lock().unwrap() = Some(2);
		leader_tx.send(Some(2)).unwrap();

		// Release the old hydrator only after epoch 2 begins awaiting join; epoch 2
		// must wait until the old hydrator finishes and must never see stale writes.
		let new_events = events.clone();
		let new_mirror = mirror.clone();
		let new_epoch = current_epoch.clone();
		let new_task = tokio::spawn(async move {
			let res = await_hydrator_for_epoch(&mut in_flight, &mut leader_rx, 2, move || {
				new_events.lock().unwrap().push("new-entered");
				assert_eq!(*new_epoch.lock().unwrap(), Some(2));
				std::fs::write(&new_mirror, b"fresh-epoch-2")?;
				Ok(())
			})
			.await;
			(res, in_flight)
		});

		release_tx.send(()).unwrap();
		let (new_wait, remaining) = new_task.await.unwrap();
		assert!(matches!(new_wait, HydrationWait::Completed(Ok(Ok(())))));
		assert!(remaining.is_none());
		assert_eq!(std::fs::read(&mirror).unwrap(), b"fresh-epoch-2");
		assert_eq!(
			*events.lock().unwrap(),
			vec!["old-entered", "old-aborted", "new-entered"]
		);
	}

	struct IdleKube;

	#[async_trait::async_trait]
	impl super::KubeTransport for IdleKube {
		async fn get(&self, _: &str) -> anyhow::Result<Option<k8s_openapi::api::core::v1::Pod>> {
			Ok(None)
		}
		async fn list(&self, _: &str) -> anyhow::Result<Vec<k8s_openapi::api::core::v1::Pod>> {
			Ok(Vec::new())
		}
		async fn create(
			&self,
			_: &k8s_openapi::api::core::v1::Pod,
		) -> anyhow::Result<k8s_openapi::api::core::v1::Pod> {
			unimplemented!()
		}
		async fn delete(&self, _: &str, _: &str, _: Duration) -> anyhow::Result<()> {
			Ok(())
		}
		async fn patch(
			&self,
			_: &str,
			_: serde_json::Value,
		) -> anyhow::Result<k8s_openapi::api::core::v1::Pod> {
			unimplemented!()
		}
		async fn resize(
			&self,
			_: &str,
			_: serde_json::Value,
		) -> anyhow::Result<k8s_openapi::api::core::v1::Pod> {
			unimplemented!()
		}
		fn watch(&self, _: &str) -> crate::kube_transport::Watch {
			unimplemented!()
		}
		async fn exec(&self, _: crate::kube_transport::Exec) -> crate::kube_transport::Execution {
			unimplemented!()
		}
	}

	fn test_controller(
		dir: &tempfile::TempDir,
		pg: Arc<crate::journal::postgres::PostgresJournal>,
	) -> Arc<super::Controller> {
		let controller = super::Controller::new(
			Arc::new(IdleKube),
			dir.path().to_owned(),
			serde_json::json!({
				"resolved_image_source": "nodeCache",
				"runtime_class": "runsc",
				"image": "test",
				"maximum_seconds": 60,
			}),
		)
		.with_postgres_journal(pg);
		Arc::new(controller)
	}

	#[tokio::test]
	async fn lease_held_without_serving_epoch_blocks_admission_health_index_and_non_health_routes()
	{
		use super::ControlPlane as _;
		use crate::journal::postgres::{MockLeaseReply, PostgresJournal};
		use tower::ServiceExt as _;

		let dir = tempfile::tempdir().unwrap();
		let instance = uuid::Uuid::new_v4();
		let pg = PostgresJournal::mock_for_test(|| MockLeaseReply::NotAcquired);
		let controller = test_controller(&dir, pg.clone());

		// First acquisition: lease held for epoch 1, but hydration has not run.
		pg.set_lease_for_test(true, 1, instance, Duration::from_secs(30));
		assert!(controller.is_leader_active());
		assert!(!controller.is_serving_active());
		assert!(!controller.admitted());
		let health = controller.health().await.unwrap();
		assert_eq!(health.instance, instance);
		assert!(!health.verified);
		assert!(
			controller.index.lock().unwrap().is_none(),
			"health() must not build an index before serving begins"
		);

		let app = crate::routes(controller.clone());
		let req = axum::http::Request::builder()
			.method("GET")
			.uri("/v1/activity")
			.extension(crate::listener::Access::Full)
			.body(axum::body::Body::empty())
			.unwrap();
		let resp = app.oneshot(req).await.unwrap();
		assert_eq!(resp.status(), axum::http::StatusCode::SERVICE_UNAVAILABLE);

		// Simulate stale state left from an earlier served epoch 1 after acquiring epoch 2.
		assert!(pg.pin_serving_epoch(1));
		controller.admit_for_test();
		pg.set_lease_for_test(true, 2, instance, Duration::from_secs(30));
		assert!(!controller.is_leader_active());
		assert!(!controller.is_serving_active());
		assert!(!controller.admitted());
		assert!(
			pg.put_relative("stale.json", &serde_json::json!({"stale": true}))
				.is_err(),
			"writes must be refused once the lease epoch diverges from the pinned serving epoch"
		);

		let app = crate::routes(controller);
		let req = axum::http::Request::builder()
			.method("GET")
			.uri("/v1/activity")
			.extension(crate::listener::Access::Full)
			.body(axum::body::Body::empty())
			.unwrap();
		let resp = app.oneshot(req).await.unwrap();
		assert_eq!(resp.status(), axum::http::StatusCode::SERVICE_UNAVAILABLE);
	}

	#[tokio::test]
	async fn serving_opens_after_hydration_and_activation() {
		use crate::journal::postgres::{MockLeaseReply, PostgresJournal};
		use tower::ServiceExt as _;

		let dir = tempfile::tempdir().unwrap();
		let instance = uuid::Uuid::new_v4();
		let pg = PostgresJournal::mock_for_test(move || MockLeaseReply::Acquired {
			epoch: 1,
			runner_instance: instance,
			ttl: Duration::from_secs(30),
		});
		let controller = test_controller(&dir, pg.clone());
		let monitor_ctrl = controller.clone();
		let monitor_pg = pg.clone();
		let monitor = tokio::spawn(async move {
			monitor_ctrl
				.monitor_with_postgres_interval(&monitor_pg, Duration::from_millis(15))
				.await
		});

		tokio::time::timeout(Duration::from_secs(2), async {
			while !controller.is_serving_active() {
				tokio::time::sleep(Duration::from_millis(10)).await;
			}
		})
		.await
		.unwrap();

		let app = crate::routes(controller);
		let req = axum::http::Request::builder()
			.method("GET")
			.uri("/v1/activity")
			.extension(crate::listener::Access::Full)
			.body(axum::body::Body::empty())
			.unwrap();
		let resp = app.oneshot(req).await.unwrap();
		assert_ne!(resp.status(), axum::http::StatusCode::SERVICE_UNAVAILABLE);
		monitor.abort();
	}

	#[tokio::test]
	async fn lease_loss_exits_after_serving_and_retries_before_serving() {
		use crate::journal::postgres::{MockLeaseReply, PostgresJournal};

		// Case 1: loss during hydration (before serving) retries in place and serves epoch 2.
		let dir1 = tempfile::tempdir().unwrap();
		let instance = uuid::Uuid::new_v4();
		let phase = Arc::new(AtomicUsize::new(0));
		let acquire_phase = phase.clone();
		let hydrated = Arc::new(AtomicUsize::new(0));
		let hydrate_phase = phase.clone();
		let hydrate_count = hydrated.clone();
		let pg1 = PostgresJournal::mock_with_hydrate_for_test(
			move || match acquire_phase.load(Ordering::Acquire) {
				0 => MockLeaseReply::Acquired {
					epoch: 1,
					runner_instance: instance,
					ttl: Duration::from_secs(30),
				},
				1 => MockLeaseReply::NotAcquired,
				_ => MockLeaseReply::Acquired {
					epoch: 2,
					runner_instance: instance,
					ttl: Duration::from_secs(30),
				},
			},
			move |epoch| {
				hydrate_count.fetch_add(1, Ordering::AcqRel);
				if epoch == 1 {
					hydrate_phase.store(1, Ordering::Release);
					return Err(std::io::Error::other("lost before serving"));
				}
				Ok(crate::journal::postgres::HydratePage::Rows(Vec::new()))
			},
		);
		let ctrl1 = test_controller(&dir1, pg1.clone());
		let m1_ctrl = ctrl1.clone();
		let m1_pg = pg1.clone();
		let m1 = tokio::spawn(async move {
			m1_ctrl
				.monitor_with_postgres_interval(&m1_pg, Duration::from_millis(15))
				.await
		});
		tokio::time::timeout(Duration::from_secs(2), async {
			while hydrated.load(Ordering::Acquire) == 0 {
				tokio::time::sleep(Duration::from_millis(10)).await;
			}
		})
		.await
		.unwrap();
		assert!(!m1.is_finished());
		assert!(!ctrl1.is_serving_active());
		phase.store(2, Ordering::Release);
		tokio::time::timeout(Duration::from_secs(2), async {
			while !ctrl1.is_serving_active() {
				tokio::time::sleep(Duration::from_millis(10)).await;
			}
		})
		.await
		.unwrap();
		assert_eq!(ctrl1.serving_epoch(), Some(2));
		m1.abort();

		// Case 2: loss after serving returns Err so main exits for a clean restart.
		let dir2 = tempfile::tempdir().unwrap();
		let lost = Arc::new(AtomicBool::new(false));
		let acquire_lost = lost.clone();
		let pg2 = PostgresJournal::mock_for_test(move || {
			if acquire_lost.load(Ordering::Acquire) {
				MockLeaseReply::NotAcquired
			} else {
				MockLeaseReply::Acquired {
					epoch: 5,
					runner_instance: instance,
					ttl: Duration::from_secs(30),
				}
			}
		});
		let ctrl2 = test_controller(&dir2, pg2.clone());
		let m2_ctrl = ctrl2.clone();
		let m2_pg = pg2.clone();
		let m2 = tokio::spawn(async move {
			m2_ctrl
				.monitor_with_postgres_interval(&m2_pg, Duration::from_millis(15))
				.await
		});
		tokio::time::timeout(Duration::from_secs(2), async {
			while !ctrl2.is_serving_active() {
				tokio::time::sleep(Duration::from_millis(10)).await;
			}
		})
		.await
		.unwrap();
		lost.store(true, Ordering::Release);
		let outcome = tokio::time::timeout(Duration::from_secs(2), m2)
			.await
			.unwrap()
			.unwrap();
		assert!(outcome.is_err(), "loss after serving must return Err");
	}

	#[tokio::test]
	async fn single_failed_renewal_inside_lease_window_does_not_end_monitor() {
		use crate::journal::postgres::{MockLeaseReply, PostgresJournal};

		let dir = tempfile::tempdir().unwrap();
		let instance = uuid::Uuid::new_v4();
		let calls = Arc::new(AtomicUsize::new(0));
		let acquire_calls = calls.clone();
		let pg = PostgresJournal::mock_for_test(move || {
			let n = acquire_calls.fetch_add(1, Ordering::AcqRel);
			if n == 2 {
				MockLeaseReply::Error("transient network blip")
			} else {
				MockLeaseReply::Acquired {
					epoch: 3,
					runner_instance: instance,
					ttl: Duration::from_secs(30),
				}
			}
		});
		let controller = test_controller(&dir, pg.clone());
		let m_ctrl = controller.clone();
		let m_pg = pg.clone();
		let monitor = tokio::spawn(async move {
			m_ctrl
				.monitor_with_postgres_interval(&m_pg, Duration::from_millis(15))
				.await
		});
		tokio::time::timeout(Duration::from_secs(2), async {
			// Renewals go on while the first lease still loads the journal.
			while calls.load(Ordering::Acquire) < 5 || !controller.is_serving_active() {
				tokio::time::sleep(Duration::from_millis(10)).await;
			}
		})
		.await
		.unwrap();
		assert!(
			!monitor.is_finished(),
			"monitor must survive one failed renewal inside TTL"
		);
		assert!(controller.is_serving_active());
		monitor.abort();
	}

	#[tokio::test]
	async fn pinned_journal_refuses_new_epoch_writes_and_exits_monitor() {
		use crate::journal::postgres::{MockLeaseReply, PostgresJournal};

		let dir = tempfile::tempdir().unwrap();
		let instance = uuid::Uuid::new_v4();
		let bumped = Arc::new(AtomicBool::new(false));
		let acquire_bumped = bumped.clone();
		let pg = PostgresJournal::mock_for_test(move || {
			let epoch = if acquire_bumped.load(Ordering::Acquire) {
				11
			} else {
				10
			};
			MockLeaseReply::Acquired {
				epoch,
				runner_instance: instance,
				ttl: Duration::from_secs(30),
			}
		});
		let controller = test_controller(&dir, pg.clone());
		let m_ctrl = controller.clone();
		let m_pg = pg.clone();
		let monitor = tokio::spawn(async move {
			m_ctrl
				.monitor_with_postgres_interval(&m_pg, Duration::from_millis(15))
				.await
		});
		tokio::time::timeout(Duration::from_secs(2), async {
			while !controller.is_serving_active() {
				tokio::time::sleep(Duration::from_millis(10)).await;
			}
		})
		.await
		.unwrap();
		assert_eq!(pg.pinned_epoch(), Some(10));

		// Hand out epoch 11 while the process is pinned to epoch 10.
		bumped.store(true, Ordering::Release);
		let outcome = tokio::time::timeout(Duration::from_secs(2), monitor)
			.await
			.unwrap()
			.unwrap();
		assert!(
			outcome.is_err(),
			"monitor must exit when DB hands out a new epoch after serving"
		);
		assert!(!controller.is_serving_active());
		assert_eq!(pg.pinned_epoch(), Some(10));
		assert!(
			pg.put_relative("stale.json", &serde_json::json!({"epoch": 10}))
				.is_err(),
			"put_relative must refuse writes once epoch 11 was rejected"
		);
	}

	#[tokio::test]
	async fn fenced_leader_steps_down_while_its_renewal_is_stalled() {
		use crate::journal::postgres::{MockLeaseReply, PostgresJournal};

		let dir = tempfile::tempdir().unwrap();
		let instance = uuid::Uuid::new_v4();
		let stall = Arc::new(AtomicBool::new(false));
		let stalled = Arc::new(AtomicBool::new(false));
		let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
		let gate = std::sync::Mutex::new(release_rx);
		let (acquire_stall, acquire_stalled) = (stall.clone(), stalled.clone());
		let pg = PostgresJournal::mock_for_test(move || {
			if acquire_stall.load(Ordering::Acquire) {
				acquire_stalled.store(true, Ordering::Release);
				let _ = gate.lock().unwrap().recv_timeout(Duration::from_secs(5));
			}
			MockLeaseReply::Acquired {
				epoch: 7,
				runner_instance: instance,
				// Far beyond the test, so only the fence can end leadership.
				ttl: Duration::from_secs(30),
			}
		});
		let controller = test_controller(&dir, pg.clone());
		let (m_ctrl, m_pg) = (controller.clone(), pg.clone());
		let monitor = tokio::spawn(async move {
			m_ctrl
				.monitor_with_postgres_interval(&m_pg, Duration::from_millis(20))
				.await
		});
		let reached = |flag: Box<dyn Fn() -> bool + Send>| async move {
			tokio::time::timeout(Duration::from_secs(2), async {
				while !flag() {
					tokio::time::sleep(Duration::from_millis(5)).await;
				}
			})
			.await
			.unwrap();
		};
		let serving = controller.clone();
		reached(Box::new(move || serving.is_serving_active())).await;
		stall.store(true, Ordering::Release);
		reached(Box::new(move || stalled.load(Ordering::Acquire))).await;

		// A fenced write drops the local lease while the renewal hangs.
		pg.step_down();
		let outcome = tokio::time::timeout(Duration::from_secs(2), monitor)
			.await
			.expect("a fenced leader must stop without waiting for the renewal or the TTL")
			.unwrap();
		assert!(
			outcome.is_err(),
			"a serving leader exits after it is fenced"
		);
		assert!(!controller.is_serving_active());
		let _ = release_tx.send(());
	}

	#[tokio::test]
	async fn stalled_renewal_expires_leader_and_cancels_supervision_without_waiting() {
		use crate::journal::postgres::{MockLeaseReply, PostgresJournal};

		let dir = tempfile::tempdir().unwrap();
		let instance = uuid::Uuid::new_v4();
		let calls = Arc::new(AtomicUsize::new(0));
		let stall = Arc::new(AtomicBool::new(false));
		let stalled = Arc::new(AtomicBool::new(false));
		let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
		let gate = Arc::new(std::sync::Mutex::new(Some(release_rx)));
		let acquire_calls = calls.clone();
		let acquire_stall = stall.clone();
		let acquire_stalled = stalled.clone();
		let acquire_gate = gate.clone();
		let pg = PostgresJournal::mock_for_test(move || {
			acquire_calls.fetch_add(1, Ordering::AcqRel);
			if acquire_stall.load(Ordering::Acquire) {
				// Simulate a stalled database renewal that outlives the local TTL.
				acquire_stalled.store(true, Ordering::Release);
				if let Some(rx) = acquire_gate.lock().unwrap().take() {
					let _ = rx.recv_timeout(Duration::from_secs(5));
				}
				return MockLeaseReply::Acquired {
					epoch: 7,
					runner_instance: instance,
					ttl: Duration::from_secs(30),
				};
			}
			MockLeaseReply::Acquired {
				epoch: 7,
				runner_instance: instance,
				ttl: Duration::from_millis(250),
			}
		});
		let controller = test_controller(&dir, pg.clone());
		let m_ctrl = controller.clone();
		let m_pg = pg.clone();
		let monitor = tokio::spawn(async move {
			m_ctrl
				.monitor_with_postgres_interval(&m_pg, Duration::from_millis(20))
				.await
		});
		// Wait until hydration completes and the monitor is actively serving epoch 7
		// before stalling the single-threaded mock DB worker.
		tokio::time::timeout(Duration::from_secs(2), async {
			while !controller.is_serving_active() {
				tokio::time::sleep(Duration::from_millis(5)).await;
			}
		})
		.await
		.unwrap();

		stall.store(true, Ordering::Release);
		tokio::time::timeout(Duration::from_secs(2), async {
			while !stalled.load(Ordering::Acquire) {
				tokio::time::sleep(Duration::from_millis(5)).await;
			}
		})
		.await
		.unwrap();
		let calls_when_stalled = calls.load(Ordering::Acquire);

		// Even while the renewal remains blocked, expiry must cancel
		// supervision and exit the monitor promptly at the local TTL.
		let outcome = tokio::time::timeout(Duration::from_secs(2), monitor)
			.await
			.expect("monitor must step down at TTL without waiting for stalled renewal")
			.unwrap();
		assert!(outcome.is_err(), "serving leader must exit on TTL expiry");
		assert!(!controller.is_serving_active());
		assert_eq!(
			calls.load(Ordering::Acquire),
			calls_when_stalled,
			"must never spawn a second concurrent renewal while one is pending"
		);

		let _ = release_tx.send(());
	}
}
