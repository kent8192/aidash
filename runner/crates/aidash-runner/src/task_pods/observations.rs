//! What the Runner saw. The server owns every transition and deadline (ADR 0217, 0235).
use super::*;
use aidash_runner_protocol::task::{
	BaseObservation, LiveProcess, ObservationEvent, ObservationPoll, Reservation, Snapshot,
	SnapshotNode, SnapshotPod, SnapshotVolume,
};
use k8s_openapi::api::core::v1::{PersistentVolumeClaim, Pod};
use std::collections::{HashMap, HashSet};

const EVENT_LIMIT: usize = 10_000;

/// The events of this Runner start. A restart lists everything again under a
/// new boot, which resets the server's cursor.
pub(crate) struct ObservationState {
	boot: Uuid,
	sequence: u64,
	events: Vec<(u64, ObservationEvent)>,
	ended: HashSet<String>,
	tracked: HashMap<String, Identity>,
}

impl ObservationState {
	pub(crate) fn new() -> Self {
		Self {
			boot: Uuid::new_v4(),
			sequence: 0,
			events: Vec::new(),
			ended: HashSet::new(),
			tracked: HashMap::new(),
		}
	}

	/// Report the end of one Pod UID once.
	fn pod_gone(&mut self, uid: String, pod: Identity, reason: &str, observed_at: &str) {
		self.tracked.remove(&uid);
		if !self.ended.insert(uid.clone()) {
			return;
		}
		self.sequence += 1;
		let event = ObservationEvent {
			pod_id: Some(pod.pod_id),
			task_layer_id: pod.task_layer_id,
			pod_generation: Some(pod.pod_generation),
			task_generation: pod.task_generation,
			observed_at: observed_at.to_owned(),
			kind: "pod_gone".into(),
			detail: [("uid", uid.as_str()), ("reason", reason)]
				.map(|(k, v)| (k.to_owned(), v.into()))
				.into_iter()
				.collect(),
		};
		self.events.push((self.sequence, event));
		let excess = self.events.len().saturating_sub(EVENT_LIMIT);
		self.events.drain(..excess);
	}
}

/// The Execution Pod row, incarnation and Task a Pod's labels name.
#[derive(Clone, Copy)]
struct Identity {
	pod_id: Uuid,
	pod_generation: u64,
	task_layer_id: Option<Uuid>,
	task_generation: Option<u64>,
}

fn canonical(s: &str) -> Option<Uuid> {
	Uuid::parse_str(s).ok().filter(|u| u.to_string() == s)
}

impl Identity {
	fn of(pod: &Pod) -> Option<Self> {
		let meta = &pod.metadata;
		if live::probe(meta) {
			return None;
		}
		let task_generation = live::generation(meta, live::TASK_GENERATION);
		let layer = live::label(meta, live::LAYER).and_then(canonical)?;
		Some(Self {
			pod_id: live::label(meta, live::POD).and_then(canonical)?,
			pod_generation: live::generation(meta, live::POD_GENERATION)?,
			task_layer_id: task_generation.map(|_| layer),
			task_generation,
		})
	}

	/// The part of a placement that names the journal of this incarnation.
	fn placement(&self) -> V {
		json!({"pod_id":self.pod_id,"pod_generation":self.pod_generation})
	}
}

fn rfc3339_utc(secs: i64) -> String {
	chrono::DateTime::<chrono::Utc>::from_timestamp(secs, 0)
		.unwrap_or_default()
		.format("%Y-%m-%dT%H:%M:%SZ")
		.to_string()
}

fn image_digest(raw: &str) -> Option<String> {
	let cleaned = ["containerd://", "docker-pullable://", "docker://"]
		.iter()
		.find_map(|scheme| raw.strip_prefix(scheme))
		.unwrap_or(raw);
	let digest = cleaned.rsplit('@').next()?;
	base_transfer::digest(digest.strip_prefix("sha256:")?).ok()?;
	Some(digest.to_owned())
}

/// Whether the memory limit ended the sandbox that runs the commands.
pub(crate) fn out_of_memory(pod: &Pod) -> bool {
	pod.status
		.iter()
		.flat_map(|s| s.container_statuses.iter().flatten())
		.filter(|c| c.name == "execution")
		.filter_map(|c| c.state.as_ref()?.terminated.as_ref())
		.any(|end| end.reason.as_deref() == Some("OOMKilled"))
}

/// Persist the same reason whether suspension or the monitor sees the exit first.
pub(crate) fn terminal_reason(pod: &Pod) -> Option<&'static str> {
	if out_of_memory(pod) {
		return Some("pod_oom");
	}
	let status = pod.status.as_ref()?;
	if (status.phase.as_deref() == Some("Failed") && status.reason.as_deref() == Some("Evicted"))
		|| status
			.init_container_statuses
			.iter()
			.chain(&status.container_statuses)
			.flatten()
			.any(|c| {
				let end = c.state.as_ref().and_then(|s| s.terminated.as_ref());
				matches!(
					end.and_then(|e| e.reason.as_deref()),
					Some("OOMKilled" | "Evicted")
				)
			}) {
		return Some("pod_evicted");
	}
	live::ended(pod).then_some("pod_lost")
}

/// Kubernetes evidence first, then the reason this Runner stopped the Pod for.
fn end_reason(pod: Option<&Pod>, recorded: Option<&str>) -> &'static str {
	let observed = pod
		.and_then(terminal_reason)
		.filter(|reason| *reason != "pod_lost");
	match observed.or(recorded) {
		Some("pod_oom") => "oom",
		Some("pod_evicted") => "evicted",
		Some("pod_lost" | "startup_failed") | None => "lost",
		Some(_) => "stopped",
	}
}

pub(crate) fn unschedulable(pod: &Pod) -> bool {
	condition(pod, "PodScheduled", "False", Some("Unschedulable"))
}

pub(super) fn condition(pod: &Pod, kind: &str, status: &str, reason: Option<&str>) -> bool {
	pod.status
		.iter()
		.flat_map(|s| s.conditions.iter().flatten())
		.any(|c| {
			c.type_ == kind
				&& c.status == status
				&& reason.is_none_or(|r| c.reason.as_deref() == Some(r))
		})
}

impl Controller {
	pub(crate) async fn observe(&self, boot: Option<Uuid>, after: u64) -> Reply<ObservationPoll> {
		// Held across the lists: an older one must never report a newer Pod gone.
		let mut state = self.observations.lock().await;
		let observed_at = now();
		// The server reads absence from a complete snapshot, so one failed list
		// must fail the poll.
		let (pods, claims, nodes) = tokio::try_join!(
			self.kube.list(live::LAYER),
			self.kube.list_claims(live::LAYER),
			self.kube.list_nodes()
		)
		.map_err(|_| unavailable())?;
		let claims: HashMap<String, PersistentVolumeClaim> = claims
			.into_iter()
			.filter(|claim| !live::probe(&claim.metadata))
			.filter_map(|claim| Some((claim.metadata.name.clone()?, claim)))
			.collect();

		let mut snapshot = Snapshot {
			pods: Vec::new(),
			volumes: claims.values().filter_map(volume).collect(),
			nodes: nodes.iter().filter_map(node).collect(),
		};
		let mut seen = HashMap::new();
		let mut ended = Vec::new();
		for pod in &pods {
			let (Some(identity), Some(uid)) = (Identity::of(pod), &pod.metadata.uid) else {
				continue;
			};
			if live::ended(pod) {
				let recorded = self.recorded_stop(&identity)?;
				ended.push((
					uid.clone(),
					identity,
					end_reason(Some(pod), recorded.as_deref()),
				));
				continue;
			}
			seen.insert(uid.clone(), identity);
			let snapshot_pod = self.snapshot_pod(pod, uid, identity, &claims)?;
			if live::uses_empty_dir(pod)
				&& let Some(claim_uid) = snapshot_pod.claim_uid.clone()
			{
				let bytes = pod
					.spec
					.as_ref()
					.and_then(|spec| spec.volumes.as_ref())
					.and_then(|vols| vols.iter().find(|v| v.name == "scratch"))
					.and_then(|v| v.empty_dir.as_ref())
					.and_then(|ed| ed.size_limit.as_ref())
					.and_then(|q| memory_bytes(&q.0));
				snapshot.volumes.push(SnapshotVolume {
					task_layer_id: live::label(&pod.metadata, live::LAYER)
						.and_then(canonical)
						.unwrap_or(identity.pod_id),
					claim_uid: Some(claim_uid),
					bytes,
				});
			}
			snapshot.pods.push(snapshot_pod);
		}

		let gone: Vec<_> = state
			.tracked
			.iter()
			.filter(|(uid, _)| {
				!seen.contains_key(*uid) && !ended.iter().any(|(other, ..)| other == *uid)
			})
			.map(|(uid, identity)| (uid.clone(), *identity))
			.collect();
		for (uid, identity) in gone {
			let recorded = self.recorded_stop(&identity)?;
			ended.push((uid, identity, end_reason(None, recorded.as_deref())));
		}
		state.tracked.extend(seen);
		let at = rfc3339_utc(observed_at as i64);
		for (uid, identity, reason) in ended {
			state.pod_gone(uid, identity, reason, &at);
		}
		let cursor = if boot == Some(state.boot) { after } else { 0 };
		Ok(ObservationPoll {
			boot: state.boot,
			next: state.sequence,
			observed_at: observed_at as i64,
			settled_at: observed_at as i64,
			complete: true,
			snapshot,
			observations: state
				.events
				.iter()
				.filter(|(sequence, _)| *sequence > cursor)
				.map(|(_, event)| event.clone())
				.collect(),
			warm_pool_size: self.config["warm_pool_size"]
				.as_u64()
				.map_or(2, |n| u8::try_from(n).unwrap_or(u8::MAX)),
		})
	}

	/// Why this Runner stopped, or is about to stop, a Pod incarnation.
	fn recorded_stop(&self, identity: &Identity) -> Reply<Option<String>> {
		let journal = self.task_journal(&identity.placement())?;
		for file in ["retire.json", "stopped.json"] {
			if let Some(reason) = load(&journal.join(file))?["reason"].as_str() {
				return Ok(Some(reason.to_owned()));
			}
		}
		Ok(None)
	}

	fn snapshot_pod(
		&self,
		pod: &Pod,
		uid: &str,
		identity: Identity,
		claims: &HashMap<String, PersistentVolumeClaim>,
	) -> Reply<SnapshotPod> {
		let spec = pod.spec.as_ref();
		let serving = condition(pod, "Ready", "True", None);
		let base = self.base_observation(pod, uid, &identity, serving)?;
		let body = json!({"placement":identity.placement()});
		let idle_seconds = self.execution_scope(&body)?.idle_seconds(&body, uid)?;
		let requests = json!(spec.and_then(|s| s.resources.as_ref()));
		Ok(SnapshotPod {
			pod_id: identity.pod_id,
			task_layer_id: identity.task_layer_id,
			pod_generation: identity.pod_generation,
			task_generation: identity.task_generation,
			uid: Some(uid.to_owned()),
			node: spec.and_then(|s| s.node_name.clone()),
			ready: serving
				&& pod.metadata.deletion_timestamp.is_none()
				&& base.as_ref().is_none_or(|b| b.compatible),
			claim_uid: {
				let claim = storage::pod_claim_name(pod).and_then(|name| claims.get(&name));
				live::ephemeral_claim_uid(pod, claim)
			},
			reservation: reservation::resources(&requests["requests"]).and_then(
				|(cpu, memory_bytes)| {
					Some(Reservation {
						cpu_millis: cpu.try_into().ok()?,
						memory_bytes,
					})
				},
			),
			capacity: if condition(pod, "PodResizePending", "True", Some("Deferred")) {
				Some("resize_deferred".into())
			} else {
				unschedulable(pod).then(|| "unschedulable".into())
			},
			base,
			idle_seconds,
		})
	}

	/// The base a Pod runs, once its helper answered. A Pod that is still
	/// starting has proved nothing, and the server stops an incompatible one.
	fn base_observation(
		&self,
		pod: &Pod,
		uid: &str,
		identity: &Identity,
		serving: bool,
	) -> Reply<Option<BaseObservation>> {
		let placement = identity.placement();
		let record = self.space_record(&placement)?;
		let verdict = record["compatible"]
			.as_bool()
			.filter(|_| record["pod_uid"] == uid);
		let Some(compatible) = verdict.or(serving.then_some(true)) else {
			return Ok(None);
		};
		let image = pod
			.spec
			.iter()
			.flat_map(|s| &s.containers)
			.find(|c| c.name == "execution")
			.and_then(|c| c.image.as_deref());
		let running = pod
			.status
			.iter()
			.flat_map(|s| s.container_statuses.iter().flatten())
			.find(|c| c.name == "execution")
			.map(|c| c.image_id.as_str());
		let digest = running
			.and_then(image_digest)
			.or_else(|| image.and_then(image_digest));
		let (Ok(pod_uid), Some(base_digest)) = (Uuid::parse_str(uid), digest) else {
			return Ok(None);
		};
		// The image a new Pod gets.
		let configured = self.config["pod_image"]
			.as_str()
			.or_else(|| self.config["helper_image"].as_str());
		let live_processes = self
			.execution_scope(&json!({"placement":placement}))?
			.records()?
			.iter()
			.filter(|r| {
				r["pod_uid"] == uid && matches!(r["status"].as_str(), Some("queued" | "running"))
			})
			.filter_map(|r| {
				Some(LiveProcess {
					operation_id: Uuid::parse_str(r["operation_id"].as_str()?).ok()?,
					background: r["background"] == true,
					deadline: r["deadline"].as_f64().map(|t| t as i64),
				})
			})
			.collect();
		Ok(Some(BaseObservation {
			pod_uid,
			base_digest,
			compatible,
			update_pending: configured.is_some() && image != configured,
			immediate_update_requested: self.config["base_apply_immediately"] == true,
			first_update_detected_at: None,
			compatibility_status: Some(
				if compatible {
					"compatible"
				} else {
					"incompatible"
				}
				.into(),
			),
			update_deadline: None,
			live_processes,
		}))
	}
}

fn volume(claim: &PersistentVolumeClaim) -> Option<SnapshotVolume> {
	let capacity = claim.status.as_ref().and_then(|s| s.capacity.as_ref());
	Some(SnapshotVolume {
		task_layer_id: live::label(&claim.metadata, live::LAYER).and_then(canonical)?,
		claim_uid: Some(claim.metadata.uid.clone()?),
		bytes: capacity
			.and_then(|c| c.get("storage"))
			.and_then(|q| memory_bytes(&q.0)),
	})
}

fn node(node: &V) -> Option<SnapshotNode> {
	let text = |v: &V| v.as_str().map(str::to_owned);
	Some(SnapshotNode {
		name: text(&node["metadata"]["name"])?,
		uid: text(&node["metadata"]["uid"]),
		boot_id: text(&node["status"]["nodeInfo"]["bootID"]),
	})
}
