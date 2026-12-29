//! Runner observations (#1731 contract): `GET /v3/task-pods/observations`
//! replaces the lease poll and its confirmation. Each poll becomes
//! observations for the reducer: the snapshot's Pods start or renew, its
//! complete lists prove absence, and its events are applied as they are.
use super::*;
use crate::database::sweep;
use aidash_application::{
	ports::capabilities::{execution_pod::task::BaseObservation, runner::RunnerTransport as _},
	tenancy::{DeploymentScopeReason, TenancyScope},
};
use aidash_domain::scratch::base_update::BaseUpdate;
use aidash_domain::scratch::lifecycle::observation::ORPHAN_VOLUME_GRACE;
use aidash_domain::scratch::lifecycle::{
	IDLE_STOP, Ignored, Incarnation, Observation, ObservationKind, PodEndReason,
};
use serde::Deserialize;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::{LazyLock, Mutex};
use tokio::sync::Notify;

static WAKE: LazyLock<Notify> = LazyLock::new(Notify::new);

/// The Runner boot and cursor this server polled last. A new server starts
/// without one and the Runner returns everything it holds.
static CURSOR: LazyLock<Mutex<Option<(Uuid, u64)>>> = LazyLock::new(|| Mutex::new(None));

/// The Warm Pod count the Runner asked for in its last poll reply. The
/// contract has no field for it yet (it rode on the replaced leases report),
/// so an absent field keeps the pool empty.
static WARM_POOL_SIZE: LazyLock<Mutex<Option<u8>>> = LazyLock::new(|| Mutex::new(None));

/// The Warm Pod count per active Scratch Space, once a poll answered.
pub(crate) fn warm_pool_size() -> Option<u8> {
	*WARM_POOL_SIZE.lock().expect("warm pool size")
}

/// Poll now, for instance after the Runner acknowledged an `EnsurePod`.
pub(crate) fn wake() {
	WAKE.notify_one();
}

pub(crate) fn woken() -> tokio::sync::futures::Notified<'static> {
	WAKE.notified()
}

#[derive(Debug, Deserialize)]
struct Poll {
	boot: Uuid,
	next: u64,
	/// When the snapshot was true: a listed Pod was there then, so its lease
	/// counts from this time.
	observed_at: i64,
	/// Before this time every Runner call that may create a Pod had returned,
	/// so only a Pod asked for before it can be gone by absence. A slow
	/// `EnsurePod` holds this back, never `observed_at`: one Pod creation
	/// longer than a lease would otherwise lapse every lease.
	settled_at: i64,
	complete: bool,
	#[serde(default)]
	snapshot: Snapshot,
	#[serde(default)]
	observations: Vec<serde_json::Value>,
	#[serde(default)]
	warm_pool_size: u8,
}

#[derive(Debug, Default, Deserialize)]
struct Snapshot {
	#[serde(default)]
	pods: Vec<SnapshotPod>,
	#[serde(default)]
	volumes: Vec<SnapshotVolume>,
	#[serde(default)]
	nodes: Vec<SnapshotNode>,
}

#[derive(Debug, Deserialize)]
struct SnapshotPod {
	pod_id: Uuid,
	task_layer_id: Option<Uuid>,
	pod_generation: NonZeroU64,
	task_generation: Option<NonZeroU64>,
	uid: String,
	/// Absent while the Pod is not scheduled yet.
	node: Option<String>,
	ready: bool,
	/// Absent while the Runner's cache does not hold the claim yet.
	claim_uid: Option<String>,
	#[serde(default)]
	reservation: Option<Reservation>,
	/// Why the node cannot take or grow the Pod (#1503); absent when it can.
	#[serde(default)]
	capacity: Option<PodCapacityReport>,
	/// Observed base-image compatibility and update window (ADR 0235).
	#[serde(default)]
	base: Option<BaseObservation>,
	/// Seconds since the last command ended, 0 while the Pod is held.
	#[serde(default)]
	idle_seconds: Option<u64>,
}

#[derive(Clone, Copy, Debug, Deserialize)]
pub(super) struct Reservation {
	pub(super) cpu_millis: u32,
	pub(super) memory_bytes: u64,
}

#[derive(Debug, Deserialize)]
struct SnapshotVolume {
	#[serde(default)]
	task_layer_id: Option<Uuid>,
	claim_uid: String,
	#[serde(default)]
	bytes: Option<u64>,
}

#[derive(Debug, Deserialize, serde::Serialize)]
struct SnapshotNode {
	name: String,
	#[serde(default)]
	uid: Option<String>,
	#[serde(default)]
	boot_id: Option<String>,
}

impl SnapshotNode {
	// The node column and retiring records store this incarnation key.
	// A plain Kubernetes name is a legacy record without boot evidence.
	fn key(&self) -> Result<String> {
		Ok(serde_json::to_string(self)?)
	}

	/// The incarnation a recorded key names; `None` for a bare legacy name.
	fn recorded(key: &str) -> Option<Self> {
		serde_json::from_str(key).ok()
	}

	/// Whether the Runner's report that `gone` went away proves that this
	/// recorded incarnation stopped. A report with a boot ID ends only that
	/// boot. A report with only a UID ends every boot of that Node object,
	/// which never returns. Neither reaches a boot the record cannot name.
	fn retired_by(&self, gone: &Self) -> bool {
		self.name == gone.name
			&& match (&gone.uid, &gone.boot_id) {
				(None, None) => false,
				(uid, None) => self.uid == *uid,
				(None, boot) => self.boot_id == *boot,
				(uid, boot) => self.uid == *uid && self.boot_id == *boot,
			}
	}

	fn replaced_by(&self, current: &Self) -> bool {
		self.uid
			.as_ref()
			.zip(current.uid.as_ref())
			.is_some_and(|(a, b)| a != b)
			|| self
				.boot_id
				.as_ref()
				.zip(current.boot_id.as_ref())
				.is_some_and(|(a, b)| a != b)
	}
}

/// One observation with the Pod facts a snapshot adds to it.
pub(super) struct Report {
	pub(super) observation: Observation,
	pub(super) reservation: Option<Reservation>,
	/// Present for a snapshot entry: why the node cannot take or grow the
	/// Pod, or `None` when it can.
	pub(super) capacity: Option<Option<PodCapacityReport>>,
	/// Present for a snapshot entry when the Runner observed base-image metadata.
	pub(super) base: Option<BaseObservation>,
	/// The Pod is ready and has run no command for [`IDLE_STOP`].
	pub(super) idle: bool,
}

impl Report {
	pub(super) fn of(observation: Observation) -> Self {
		Self {
			observation,
			reservation: None,
			capacity: None,
			base: None,
			idle: false,
		}
	}
}

fn scope() -> TenancyScope {
	TenancyScope::Deployment(DeploymentScopeReason::CapabilityMaintenance)
}

/// When the poll's snapshot was true and before when absence is settled, or
/// `None` when a reply from the future or older than a lease proves nothing
/// about `now` and must renew nothing.
fn evidence_window(
	poll: &Poll,
	now: DateTime<Utc>,
) -> Result<Option<(DateTime<Utc>, DateTime<Utc>)>> {
	let (Some(observed_at), Some(settled_at)) = (
		DateTime::<Utc>::from_timestamp(poll.observed_at, 0),
		DateTime::<Utc>::from_timestamp(poll.settled_at, 0),
	) else {
		return Err(Error::Invalid("invalid Runner observation time".into()));
	};
	if observed_at > now + chrono::Duration::seconds(1) || observed_at + LEASE_DURATION <= now {
		return Ok(None);
	}
	// Absence is never proven past what the snapshot saw.
	Ok(Some((observed_at, settled_at.min(observed_at))))
}

/// Poll the Runner once and apply what it saw.
pub(crate) async fn poll(outside: &mut aidash_application::OutsideTx, store: &Store) -> Result<()> {
	let _pass = sweep::Pass::start("pod_observations");
	let (boot, after) = (*CURSOR.lock().expect("cursor")).unwrap_or((Uuid::nil(), 0));
	// Capture candidates before asking the Runner. An overlapping poll can
	// establish a claim while this request is in flight. Never infer absence
	// for that new claim from this request's older inventory.
	let (pods, layers) = candidates(outside, store).await?;
	let runner = crate::bootstrap::operation_runner(store)?;
	let path = format!("/v3/task-pods/observations?boot={boot}&after={after}");
	let reply = runner.request(outside, "GET", &path, None).await?;
	let poll: Poll = serde_json::from_value(reply)?;
	let Some((observed_at, settled_at)) = evidence_window(&poll, Utc::now())? else {
		return Ok(());
	};
	let mut reports = Vec::new();
	let nodes: HashMap<_, _> = poll
		.snapshot
		.nodes
		.iter()
		.map(|n| (n.name.as_str(), n))
		.collect();
	for pod in &poll.snapshot.pods {
		// `pod_started.claim_uid` is required (#1731 contract). Without it the
		// entry does not renew the lease; the Pod still counts as listed, so
		// it is not reported gone either.
		let Some(claim_uid) = &pod.claim_uid else {
			metrics::counter!("aidash_task_layer_ignored_total", "why" => "unreadable", "event" => "observed")
				.increment(1);
			tracing::debug!(pod_id = %pod.pod_id, "Runner listed a Task Pod without its claim");
			continue;
		};
		reports.push(Report {
			observation: Observation {
				pod_id: Some(pod.pod_id),
				task_layer_id: pod.task_layer_id,
				pod_generation: Some(pod.pod_generation),
				task_generation: pod.task_generation,
				observed_at,
				kind: ObservationKind::PodStarted {
					uid: pod.uid.clone(),
					// Until the node inventory catches up, leave the binding
					// empty so the next observation can supply its boot identity.
					node: pod
						.node
						.as_deref()
						.and_then(|name| nodes.get(name))
						.filter(|node| node.uid.is_some() || node.boot_id.is_some())
						.map(|node| node.key())
						.transpose()?
						.unwrap_or_default(),
					ready: pod.ready,
					claim_uid: claim_uid.clone(),
				},
			},
			reservation: pod.reservation,
			capacity: Some(pod.capacity),
			base: pod.base.clone(),
			idle: pod.ready
				&& pod
					.idle_seconds
					.is_some_and(|idle| idle >= IDLE_STOP.num_seconds() as u64),
		});
	}
	let recorded = recorded_nodes(&pods)?;
	for event in poll.observations {
		match serde_json::from_value::<Observation>(event) {
			// A report that names the lost incarnation retires exactly the
			// recorded nodes it proves stopped.
			Ok(Observation {
				observed_at,
				kind: ObservationKind::NodeGone { node, uid, boot_id },
				..
			}) if uid.is_some() || boot_id.is_some() => reports.extend(retired_nodes(
				&recorded,
				&SnapshotNode {
					name: node,
					uid,
					boot_id,
				},
				observed_at,
			)),
			// A replayed name alone cannot establish which boot ended,
			// even for a legacy binding. Wait for inventory evidence.
			Ok(Observation {
				kind: ObservationKind::NodeGone { .. },
				..
			}) => continue,
			Ok(observation) => reports.push(Report::of(observation)),
			Err(error) => {
				metrics::counter!("aidash_task_layer_ignored_total", "why" => "unreadable", "event" => "observed")
					.increment(1);
				tracing::debug!(%error, "unreadable Runner observation ignored");
			}
		}
	}
	if poll.complete {
		reports.extend(absent(&pods, &layers, &poll.snapshot, &nodes, settled_at)?);
	}
	let mut batch = Delivery::default();
	for report in &reports {
		if let Err(error) = route(outside, store, &mut batch, report).await {
			batch.defer(error);
		}
	}
	// Independent work committed even if another slot was busy. Do not
	// advance the cursor until every delivery committed.
	*WARM_POOL_SIZE.lock().expect("warm pool size") = Some(poll.warm_pool_size);
	outbox::wake();
	if batch.wake_fold {
		super::fold::wake();
	}
	if let Some(error) = batch.error {
		return Err(error);
	}
	*CURSOR.lock().expect("cursor") = Some((poll.boot, poll.next));
	Ok(())
}

async fn candidates(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
) -> Result<(Vec<TaskPod>, Vec<TaskLayer>)> {
	let mut tx = store.control_pool.begin_with(outside, &scope()).await?;
	let mut pods = TaskPod::objects()
		.filter(TaskPod::field_id().is_not_null())
		.all_with_executor(&mut **tx)
		.await
		.map_err(DbError::from)?;
	let mut layers = TaskLayer::objects()
		.filter(TaskLayer::field_has_volume().eq(true))
		.all_with_executor(&mut **tx)
		.await
		.map_err(DbError::from)?;
	heartbeat::overlay(&mut **tx, &mut pods, &mut layers).await?;
	tx.commit().await?;
	Ok((pods, layers))
}

/// What a complete snapshot proves by absence: a live Pod generation the
/// Runner acknowledged before `settled_at` that it no longer lists, a known
/// claim it no longer lists, and a node a Pod row names that is gone or came
/// back as another machine.
fn absent(
	pods: &[TaskPod],
	layers: &[TaskLayer],
	snapshot: &Snapshot,
	nodes: &HashMap<&str, &SnapshotNode>,
	settled_at: DateTime<Utc>,
) -> Result<Vec<Report>> {
	let listed: HashSet<(Uuid, u64)> = snapshot
		.pods
		.iter()
		.map(|p| (p.pod_id, p.pod_generation.get()))
		.collect();
	let claims: HashSet<&str> = snapshot
		.volumes
		.iter()
		.map(|v| v.claim_uid.as_str())
		.chain(snapshot.pods.iter().filter_map(|p| p.claim_uid.as_deref()))
		.collect();
	let mut reports = Vec::new();
	for pod in pods {
		let requested = pod.ensured_at.is_some_and(|at| at < settled_at);
		if !(live(pod) && requested && !listed.contains(&(pod.id, pod.generation as u64))) {
			continue;
		}
		reports.push(Report::of(Observation {
			pod_id: Some(pod.id),
			task_layer_id: pod.layer_id,
			pod_generation: NonZeroU64::new(pod.generation as u64),
			task_generation: None,
			observed_at: settled_at,
			kind: ObservationKind::PodGone {
				uid: pod.uid.clone().unwrap_or_default(),
				reason: PodEndReason::Lost,
			},
		}));
	}
	for layer in layers {
		let Some(claim) = &layer.claim_uid else {
			continue;
		};
		if layer.last_active_at >= settled_at || claims.contains(claim.as_str()) {
			continue;
		}
		reports.push(Report::of(Observation {
			pod_id: None,
			task_layer_id: Some(layer.id),
			pod_generation: None,
			task_generation: NonZeroU64::new(layer.task_generation as u64),
			observed_at: settled_at,
			kind: ObservationKind::VolumeGone {
				claim_uid: Some(claim.clone()),
			},
		}));
	}
	track_orphan_volumes(snapshot, pods, layers, settled_at);
	for key in recorded_nodes(pods)? {
		let old = SnapshotNode::recorded(&key).unwrap_or_else(|| SnapshotNode {
			name: key.clone(),
			uid: None,
			boot_id: None,
		});
		let gone = nodes
			.get(old.name.as_str())
			.is_none_or(|current| old.replaced_by(current));
		if gone {
			reports.push(node_gone(key, settled_at));
		}
	}
	Ok(reports)
}

/// Every node a Pod row or one of its retiring incarnations recorded.
fn recorded_nodes(pods: &[TaskPod]) -> Result<BTreeSet<String>> {
	let mut named = BTreeSet::new();
	for pod in pods {
		named.extend(pod.node.clone());
		let retiring: Vec<Incarnation> = serde_json::from_value(pod.retiring.0.clone())?;
		named.extend(retiring.into_iter().filter_map(|old| old.node));
	}
	// An unscheduled Pod names no node.
	named.remove("");
	Ok(named)
}

/// The recorded nodes a Runner report that `gone` went away proves stopped.
/// A bare legacy name has no incarnation to compare, so it is never matched.
fn retired_nodes(
	recorded: &BTreeSet<String>,
	gone: &SnapshotNode,
	observed_at: DateTime<Utc>,
) -> Vec<Report> {
	recorded
		.iter()
		.filter(|key| SnapshotNode::recorded(key).is_some_and(|node| node.retired_by(gone)))
		.map(|key| node_gone(key.clone(), observed_at))
		.collect()
}

fn node_gone(node: String, observed_at: DateTime<Utc>) -> Report {
	Report::of(Observation {
		pod_id: None,
		task_layer_id: None,
		pod_generation: None,
		task_generation: None,
		observed_at,
		kind: ObservationKind::NodeGone {
			node,
			uid: None,
			boot_id: None,
		},
	})
}

/// Labelled claims a complete snapshot lists that no Layer with a volume
/// owns, with when they were first listed.
static ORPHAN_VOLUMES: LazyLock<Mutex<HashMap<String, OrphanVolume>>> =
	LazyLock::new(|| Mutex::new(HashMap::new()));

struct OrphanVolume {
	since: DateTime<Utc>,
	warned: bool,
}

/// Select the claims in `snapshot` that belong to neither an active/awaiting
/// Task Layer nor a live Warm Pod.
fn unowned_volumes<'a>(
	snapshot: &'a Snapshot,
	pods: &[TaskPod],
	layers: &[TaskLayer],
) -> impl Iterator<Item = &'a SnapshotVolume> {
	let claims: HashSet<&str> = layers
		.iter()
		.filter_map(|l| l.claim_uid.as_deref())
		.collect();
	let awaiting: HashSet<Uuid> = layers
		.iter()
		.filter(|l| l.claim_uid.is_none())
		.map(|l| l.id)
		.collect();
	// A Warm Pod's claim carries `pod.id` in `aidash.run/task-layer`
	// (`runner/task_pods.py`), which `snapshot.volumes` reports as `task_layer_id`.
	let warm: HashSet<Uuid> = pods
		.iter()
		.filter(|p| live(p) && p.layer_id.is_none())
		.map(|p| p.id)
		.collect();
	snapshot.volumes.iter().filter(move |volume| {
		!(claims.contains(volume.claim_uid.as_str())
			|| volume
				.task_layer_id
				.is_some_and(|id| awaiting.contains(&id) || warm.contains(&id)))
	})
}

/// Note the claims without an owning Layer (#1731 R2-Q5): one log line and
/// the overdue count once a claim stays unowned past
/// [`ORPHAN_VOLUME_GRACE`]. A claim that a Layer still waits to learn (its
/// volume exists but no Pod reported it yet) or that belongs to a live Warm Pod
/// is owned.
///
/// The contract has no call that deletes a claim without a Task, so the
/// server reports overdue claims instead of deleting them.
fn track_orphan_volumes(
	snapshot: &Snapshot,
	pods: &[TaskPod],
	layers: &[TaskLayer],
	observed_at: DateTime<Utc>,
) {
	let mut orphans = ORPHAN_VOLUMES.lock().expect("orphan volumes");
	let (overdue, newly) = note_orphans(
		&mut orphans,
		unowned_volumes(snapshot, pods, layers),
		observed_at,
	);
	for volume in newly {
		tracing::warn!(
			claim_uid = %volume.claim_uid,
			task_layer_id = ?volume.task_layer_id,
			bytes = ?volume.bytes,
			"a Task Layer volume has had no owning Layer for 24 hours"
		);
	}
	metrics::gauge!("aidash_task_layer_orphan_volumes").set(f64::from(overdue));
}

/// Keep the unowned claims of this snapshot with their first sighting; return
/// how many are past the grace and those that just passed it.
fn note_orphans<'a>(
	orphans: &mut HashMap<String, OrphanVolume>,
	unowned: impl Iterator<Item = &'a SnapshotVolume>,
	observed_at: DateTime<Utc>,
) -> (u32, Vec<&'a SnapshotVolume>) {
	let mut kept = HashMap::new();
	let mut overdue = 0_u32;
	let mut newly = Vec::new();
	for volume in unowned {
		let mut entry = orphans.remove(&volume.claim_uid).unwrap_or(OrphanVolume {
			since: observed_at,
			warned: false,
		});
		if observed_at - entry.since >= ORPHAN_VOLUME_GRACE {
			overdue += 1;
			if !entry.warned {
				entry.warned = true;
				newly.push(volume);
			}
		}
		kept.insert(volume.claim_uid.clone(), entry);
	}
	*orphans = kept;
	(overdue, newly)
}

/// Apply one report to the slot it is about: by Task Layer, else by Pod.
/// A blocked slot retries its remaining reports in order on the next
/// poll. A second refusal must not hide an unrelated delivery failure.
#[derive(Default)]
struct Delivery {
	blocked: HashSet<Uuid>,
	error: Option<Error>,
	wake_fold: bool,
}

impl Delivery {
	fn defer(&mut self, error: Error) {
		if self.error.as_ref().is_none_or(sweep::busy) {
			self.error = Some(error);
		}
	}
}

/// A node loss goes to every slot with a Pod on that node.
async fn route(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	batch: &mut Delivery,
	report: &Report,
) -> Result<()> {
	let observation = &report.observation;
	match &observation.kind {
		ObservationKind::NodeGone { node, .. } => {
			let mut tx = store.control_pool.begin_with(outside, &scope()).await?;
			let pods = TaskPod::objects()
				.filter(TaskPod::field_id().is_not_null())
				.order_by(&["id"])
				.all_with_executor(&mut **tx)
				.await
				.map_err(DbError::from)?;
			tx.commit().await?;
			for pod in pods {
				let retiring: Vec<Incarnation> = serde_json::from_value(pod.retiring.0.clone())?;
				let there = pod.node.as_ref() == Some(node)
					|| retiring.iter().any(|old| old.node.as_ref() == Some(node));
				if there {
					apply_to(outside, store, batch, pod.layer_id, Some(pod.id), report).await;
				}
			}
			Ok(())
		}
		ObservationKind::OrphanObserved { orphan, name } => {
			// The server has no row for it; deleting orphans is not part of
			// the command set (#1731 contract), so it is counted.
			tracing::debug!(
				?orphan,
				name,
				"Runner reported an object without a server row"
			);
			lifecycle::count_ignored(
				Ignored::Unrelated,
				&Event::Observed(observation.clone()),
				None,
				None,
			);
			Ok(())
		}
		_ => {
			let layer = match observation.task_layer_id {
				Some(layer) => Some(layer),
				None => match observation.pod_id {
					Some(pod) => {
						let mut tx = store.control_pool.begin_with(outside, &scope()).await?;
						let row = TaskPod::objects()
							.filter(TaskPod::field_id().eq(pod))
							.all_with_executor(&mut **tx)
							.await
							.map_err(DbError::from)?
							.pop();
						tx.commit().await?;
						match row {
							Some(row) => row.layer_id,
							None => {
								lifecycle::count_ignored(
									Ignored::Unrelated,
									&Event::Observed(observation.clone()),
									None,
									Some(pod),
								);
								return Ok(());
							}
						}
					}
					None => None,
				},
			};
			apply_to(outside, store, batch, layer, observation.pod_id, report).await;
			Ok(())
		}
	}
}

async fn apply_to(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	batch: &mut Delivery,
	layer: Option<Uuid>,
	pod: Option<Uuid>,
	report: &Report,
) {
	let subject = layer.or(pod).unwrap_or_default();
	if batch.blocked.contains(&subject) || !outside.is_usable() {
		return;
	}
	let result = sweep::attempt("pod_observation", subject, async {
		let mut tx = store.control_pool.begin_with(outside, &scope()).await?;
		let wake_fold = ingest_report(&mut tx, layer, pod, report).await?;
		tx.commit().await?;
		Ok(wake_fold)
	})
	.await;
	match result {
		Ok(true) => batch.wake_fold = true,
		Ok(false) => {}
		Err(error) => {
			batch.blocked.insert(subject);
			batch.defer(error);
		}
	}
}

#[cfg(test)]
type VolumeGoneBarrier = (
	tokio::sync::oneshot::Sender<()>,
	tokio::sync::oneshot::Receiver<()>,
);

#[cfg(test)]
static VOLUME_GONE_BARRIER: std::sync::LazyLock<
	std::sync::Mutex<HashMap<Uuid, VolumeGoneBarrier>>,
> = std::sync::LazyLock::new(Default::default);

/// Hold the next `VolumeGone` ingest for `layer` right after `lifecycle::load`
/// (first unlocked heartbeat overlay) and before the heartbeat lock/cutoff check.
#[cfg(test)]
pub(super) fn hold_volume_gone_after_load(
	layer: Uuid,
) -> (
	tokio::sync::oneshot::Receiver<()>,
	tokio::sync::oneshot::Sender<()>,
) {
	let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
	let (release_tx, release_rx) = tokio::sync::oneshot::channel();
	VOLUME_GONE_BARRIER
		.lock()
		.unwrap()
		.insert(layer, (entered_tx, release_rx));
	(entered_rx, release_tx)
}

/// Apply `report` to the slot of `layer`, or to the Warm Pod `pod`, in `tx`.
#[cfg(test)]
pub(super) async fn ingest(
	tx: &mut crate::database::native::Transaction,
	layer: Option<Uuid>,
	pod: Option<Uuid>,
	report: &Report,
) -> Result<()> {
	ingest_report(tx, layer, pod, report).await?;
	Ok(())
}

fn awaiting_ensured_claim(rows: &lifecycle::Rows) -> bool {
	rows.layer.has_volume
		&& rows.layer.claim_uid.is_none()
		&& rows.pod.as_ref().is_some_and(|pod| {
			pod.ensured_at.is_some() && PodState::parse(&pod.state).is_some_and(PodState::live)
		})
}

async fn ingest_report(
	tx: &mut crate::database::native::Transaction,
	layer: Option<Uuid>,
	pod: Option<Uuid>,
	report: &Report,
) -> Result<bool> {
	let observation = &report.observation;
	// The lease counts from when the Runner saw the Pod.
	let now = lifecycle::clock(observation.observed_at.min(Utc::now()));
	if heartbeat::renew(tx, layer, pod, report, now).await? {
		return Ok(false);
	}
	match layer {
		Some(layer) => {
			let Some(mut rows) = lifecycle::load(tx, layer).await? else {
				lifecycle::count_ignored(
					Ignored::Unrelated,
					&Event::Observed(observation.clone()),
					Some(layer),
					pod,
				);
				return Ok(false);
			};
			#[cfg(test)]
			if matches!(observation.kind, ObservationKind::VolumeGone { .. }) {
				let barrier = VOLUME_GONE_BARRIER.lock().unwrap().remove(&layer);
				if let Some((entered, release)) = barrier {
					let _ = entered.send(());
					let _ = release.await;
				}
			}
			// Lock and re-read the heartbeat before evaluating a negative
			// inventory decision so a concurrent pure renewal cannot commit
			// a newer PodStarted observation after the initial unlocked overlay.
			if matches!(observation.kind, ObservationKind::VolumeGone { .. }) {
				if let Some(pod_row) = rows.pod.as_mut() {
					heartbeat::lock_for_decision(&mut **tx, pod_row, Some(&mut rows.layer)).await?;
				}
				let stale_generation = observation
					.task_generation
					.is_some_and(|g| g.get() != rows.layer.task_generation as u64)
					|| observation.pod_generation.is_some_and(|g| {
						rows.pod
							.as_ref()
							.is_some_and(|p| g.get() != p.generation as u64)
					});
				if stale_generation
					|| rows.layer.last_active_at >= observation.observed_at
					|| rows
						.pod
						.as_ref()
						.and_then(|p| p.lease_expires_at)
						.is_some_and(|end| end - LEASE_DURATION >= observation.observed_at)
				{
					lifecycle::count_ignored(
						Ignored::Stale,
						&Event::Observed(observation.clone()),
						Some(layer),
						pod,
					);
					return Ok(false);
				}
			}
			let current = rows.pod.as_ref().is_some_and(|p| {
				Some(p.id) == observation.pod_id
					&& observation
						.pod_generation
						.is_some_and(|g| g.get() == p.generation as u64)
			});
			if current
				&& let (ObservationKind::PodStarted { uid, node, .. }, Some(row)) =
					(&observation.kind, rows.pod.as_mut())
			{
				identify_bare_node(row, uid, node);
			}
			if current
				&& let (Some(reservation), Some(row)) = (report.reservation, rows.pod.as_mut())
				&& row
					.lease_expires_at
					.is_none_or(|end| now < end && now + LEASE_DURATION >= end)
			{
				row.reservation_cpu_millis = i32::try_from(reservation.cpu_millis).ok();
				row.reservation_memory_bytes = i64::try_from(reservation.memory_bytes).ok();
			}
			let tenant = rows.layer.tenant.clone();
			let task = rows.layer.task_id;
			let awaited_claim = awaiting_ensured_claim(&rows);
			let mut applied =
				lifecycle::apply_rows(tx, rows, &Event::Observed(observation.clone()), now).await?;
			let wake_fold = applied.step.ignored.is_none()
				&& awaited_claim
				&& !awaiting_ensured_claim(&applied.rows);
			if applied.step.ignored.is_none() {
				record_capacity(
					tx,
					&tenant,
					applied.rows.layer.scratch_space_id,
					task,
					current,
					report,
				)
				.await?;
				// The Runner refuses the freeze when a command came meanwhile, and
				// the next poll asks again (ADR 0181, ADR 0278).
				if report.idle
					&& current && let Some(generation) = observation.pod_generation
					&& applied.step.slot.can_stop_idle(generation)
				{
					applied =
						lifecycle::apply_rows(tx, applied.rows, &Event::IdleStop, now).await?;
				}
				if current
					&& matches!(observation.kind, ObservationKind::PodStarted { .. })
					&& let Some(base) = &report.base
					&& let Some(pod_row) = applied.rows.pod.as_mut()
					&& let Some(stop_at) = apply_base_update_decision(pod_row, base, now)?
				{
					lifecycle::apply_rows(tx, applied.rows, &Event::BaseUpdate { stop_at }, now)
						.await?;
				}
			}
			return Ok(wake_fold);
		}
		None => match pod {
			Some(pod) => {
				let warm = lifecycle::apply_warm(
					tx,
					pod,
					Some((observation.pod_generation, &observation.kind)),
					now,
				)
				.await?;
				if matches!(observation.kind, ObservationKind::PodStarted { .. })
					&& let (Some(base), Some(mut warm_row)) = (&report.base, warm)
					&& observation
						.pod_generation
						.is_some_and(|g| g.get() == warm_row.generation as u64)
					&& let Some(stop_at) = apply_base_update_decision(&mut warm_row, base, now)?
				{
					lifecycle::apply_warm_base_update(tx, warm_row, stop_at, now).await?;
				}
			}
			None => lifecycle::count_ignored(
				Ignored::Unrelated,
				&Event::Observed(observation.clone()),
				None,
				None,
			),
		},
	}
	Ok(false)
}

/// Compute and attach the UID-bound base-update decision (ADR 0235).
/// Returns the stop deadline to schedule through the lifecycle seam when an
/// update is pending or the running Pod base is incompatible.
fn apply_base_update_decision(
	row: &mut TaskPod,
	base: &BaseObservation,
	now: DateTime<Utc>,
) -> Result<Option<DateTime<Utc>>> {
	if !base.update_pending && base.compatible {
		return Ok(None);
	}
	let uid = base.pod_uid.to_string();
	if row.uid.as_deref().is_some_and(|recorded| recorded != uid) {
		return Ok(None);
	}
	let previous: Option<BaseUpdate> = row
		.base_update
		.as_ref()
		.map(|v| serde_json::from_value(v.0.clone()))
		.transpose()?;
	let now_secs = now.timestamp();
	let timed = base
		.live_processes
		.iter()
		.any(|p| p.background && p.deadline.is_some_and(|end| end > now_secs));
	let update = BaseUpdate::observe(
		previous,
		base.pod_uid,
		now_secs,
		base.first_update_detected_at,
		!base.compatible || base.immediate_update_requested,
		timed,
	);
	row.base_update = Some(reinhardt::db::orm::Json(serde_json::to_value(update)?));
	let stop_at = if update.replace {
		now
	} else {
		DateTime::<Utc>::from_timestamp(update.update_deadline, 0).unwrap_or(now)
	};
	Ok(Some(stop_at))
}

/// A Pod row recorded before nodes carried their identity names only a
/// bare node, so a boot change on that node could never retire it. Nothing
/// proves which boot its sandbox started on, so none is recorded. When the
/// same Kubernetes Pod reports again on that node, record the Node object it
/// runs on: losing that object, unlike a later reboot, proves it stopped.
fn identify_bare_node(row: &mut TaskPod, uid: &str, seen: &str) {
	let Some(bare) = row
		.node
		.as_deref()
		.filter(|node| !node.is_empty() && SnapshotNode::recorded(node).is_none())
	else {
		return;
	};
	let Some(node) = SnapshotNode::recorded(seen) else {
		return;
	};
	if node.name != bare || node.uid.is_none() || row.uid.as_deref() != Some(uid) {
		return;
	}
	let object = SnapshotNode {
		name: node.name,
		uid: node.uid,
		boot_id: None,
	};
	if let Ok(key) = object.key() {
		row.node = Some(key);
	}
}

/// A listed Pod carries the scheduler's reason (#1503). The lifecycle
/// seam clears its hold on a confirmed end through either delivery path.
async fn record_capacity(
	tx: &mut crate::database::native::Transaction,
	tenant: &str,
	space: Uuid,
	task: Uuid,
	current: bool,
	report: &Report,
) -> Result<()> {
	match (&report.observation.kind, report.capacity) {
		(ObservationKind::PodStarted { .. }, Some(Some(capacity))) if current => {
			waits::record_pod_capacity(tx, tenant, space, task, capacity).await
		}
		(ObservationKind::PodStarted { .. }, Some(None)) if current => {
			waits::clear_reported(tx, task).await
		}
		_ => Ok(()),
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	/// The polls the Python Runner answers in `runner/fixtures/` (#1730): every
	/// field and event parses, the cursor advances only past new events, and a
	/// stale or future reply renews nothing.
	#[test]
	fn runner_observation_fixture() {
		let cases: serde_json::Value = serde_json::from_str(include_str!(concat!(
			env!("CARGO_MANIFEST_DIR"),
			"/../runner/fixtures/runner-responses.json"
		)))
		.unwrap();
		let polls = [
			"observations_initial",
			"observations_resized",
			"observations_idle",
		]
		.map(|scenario| -> Poll {
			let case = cases
				.as_array()
				.unwrap()
				.iter()
				.find(|case| case["scenario"] == scenario)
				.unwrap();
			serde_json::from_str(case["wire"].as_str().unwrap()).unwrap()
		});
		let [first, second, third] = &polls;
		assert!(first.boot == second.boot && second.boot == third.boot);
		assert!(first.next < second.next && second.next == third.next);
		assert!(third.observations.is_empty());
		for poll in [first, second] {
			assert!(poll.complete && !poll.observations.is_empty());
			// `poll()` drops an unreadable event silently, so each must parse.
			for event in &poll.observations {
				serde_json::from_value::<Observation>(event.clone()).unwrap();
			}
			let pod = &poll.snapshot.pods[0];
			assert!(pod.ready && pod.claim_uid.is_some() && pod.reservation.is_some());
			assert_eq!(poll.snapshot.volumes[0].task_layer_id, pod.task_layer_id);
			assert!(poll.snapshot.nodes[0].boot_id.is_some());
		}
		assert!(matches!(
			serde_json::from_value::<Observation>(second.observations[0].clone())
				.unwrap()
				.kind,
			ObservationKind::VolumeResized { .. }
		));
		let observed = DateTime::<Utc>::from_timestamp(first.observed_at, 0).unwrap();
		assert_eq!(
			evidence_window(first, observed).unwrap(),
			Some((observed, observed))
		);
		assert_eq!(
			evidence_window(first, observed + LEASE_DURATION).unwrap(),
			None
		);
		assert_eq!(
			evidence_window(first, observed - chrono::Duration::seconds(2)).unwrap(),
			None
		);
		assert_eq!(first.warm_pool_size, 2);
	}

	/// The poll reply in the shape the Runner sends it (#1731 contract),
	/// with every Pod fact the server records (#1503).
	#[test]
	fn every_poll_field_the_runner_sends_parses() {
		let (pod, layer) = (Uuid::new_v4(), Uuid::new_v4());
		let started = |capacity: serde_json::Value| {
			serde_json::json!({
				"pod_id": pod, "task_layer_id": layer, "pod_generation": 3,
				"task_generation": 2, "uid": "u1", "node": "n1", "ready": false,
				"claim_uid": "c1", "capacity": capacity,
			})
		};
		let poll: Poll = serde_json::from_value(serde_json::json!({
			"boot": Uuid::new_v4(), "next": 7, "observed_at": 1, "settled_at": 1, "complete": true,
			"snapshot": {
				"pods": [
					{"pod_id": pod, "task_layer_id": layer, "pod_generation": 3,
					 "task_generation": 2, "uid": "u1", "node": "n1", "ready": true,
					 "claim_uid": "c1",
					 "reservation": {"cpu_millis": 250, "memory_bytes": 536870912}},
					started(serde_json::json!("unschedulable")),
					started(serde_json::json!("resize_deferred")),
					started(serde_json::json!("evicted")),
					started(serde_json::Value::Null),
					// Not scheduled yet, and its claim not in the Runner's cache.
					{"pod_id": pod, "task_layer_id": null, "pod_generation": 1,
					 "task_generation": null, "uid": "u2", "node": null, "ready": false,
					 "claim_uid": null, "capacity": null},
				],
				"volumes": [
					{"claim_uid": "c1"},
					{"task_layer_id": layer, "claim_uid": "c2", "bytes": 21474836480_u64},
					{"task_layer_id": layer, "claim_uid": "c3", "bytes": null},
				],
				"nodes": [{"name": "n1", "uid": "x", "boot_id": "b"}],
			},
			"observations": [{"kind": "something new"}],
		}))
		.unwrap();
		let pods = &poll.snapshot.pods;
		assert_eq!(pods[0].reservation.unwrap().cpu_millis, 250);
		assert_eq!(pods[0].reservation.unwrap().memory_bytes, 512 << 20);
		assert!(pods[0].capacity.is_none());
		assert_eq!(pods[1].capacity, Some(PodCapacityReport::Unschedulable));
		assert_eq!(pods[2].capacity, Some(PodCapacityReport::ResizeDeferred));
		assert_eq!(pods[3].capacity, Some(PodCapacityReport::Evicted));
		assert!(pods[4].capacity.is_none() && pods[4].reservation.is_none());
		assert!(pods[5].node.is_none() && pods[5].claim_uid.is_none());
		assert_eq!(pods[0].node.as_deref(), Some("n1"));
		assert_eq!(poll.snapshot.volumes[0].claim_uid, "c1");
		assert_eq!(poll.snapshot.volumes[1].task_layer_id, Some(layer));
		assert_eq!(poll.snapshot.volumes[1].bytes, Some(20 << 30));
		assert!(poll.snapshot.volumes[2].bytes.is_none());
		assert_eq!(poll.snapshot.nodes[0].boot_id.as_deref(), Some("b"));
		// An observation the server cannot read is counted, not fatal.
		assert!(serde_json::from_value::<Observation>(poll.observations[0].clone()).is_err());
		// The contract carries no Warm Pod count; its absence keeps the pool empty.
		assert_eq!(poll.warm_pool_size, 0);
		// The lowercase spelling of a variant is not the wire value.
		assert!(
			serde_json::from_value::<PodCapacityReport>(serde_json::json!("resizedeferred"))
				.is_err()
		);
	}

	#[test]
	fn an_unowned_volume_is_reported_once_after_a_day() {
		let volume = |claim: &str| SnapshotVolume {
			task_layer_id: Some(Uuid::new_v4()),
			claim_uid: claim.into(),
			bytes: Some(1 << 30),
		};
		let (old, other) = (volume("old"), volume("other"));
		let start = DateTime::<Utc>::UNIX_EPOCH;
		let mut orphans = HashMap::new();
		assert_eq!(note_orphans(&mut orphans, [&old].into_iter(), start).0, 0);
		let later = start + ORPHAN_VOLUME_GRACE;
		let (overdue, newly) = note_orphans(&mut orphans, [&old, &other].into_iter(), later);
		assert_eq!((overdue, newly.len()), (1, 1));
		assert_eq!(newly[0].claim_uid, "old");
		// Still overdue, but warned once.
		let (overdue, newly) = note_orphans(&mut orphans, [&old].into_iter(), later);
		assert_eq!((overdue, newly.len()), (1, 0));
		// A claim that left the list starts over when it comes back.
		assert_eq!(note_orphans(&mut orphans, std::iter::empty(), later).0, 0);
		assert_eq!(note_orphans(&mut orphans, [&old].into_iter(), later).0, 0);
	}

	#[test]
	fn live_warm_pod_volumes_are_owned_and_stopped_warm_pod_volumes_are_orphans() {
		let now = DateTime::<Utc>::UNIX_EPOCH;
		let capacity = PodCapacity::default();
		let reservation = TaskPodReservation::default();
		let warm = |id, state: &str, layer_id| {
			let mut pod = lifecycle::pod_template(
				id,
				"acme",
				Uuid::nil(),
				None,
				layer_id,
				"image",
				capacity,
				reservation,
				now,
			);
			pod.state = state.into();
			pod
		};
		let live_warm = Uuid::new_v4();
		let stopped_warm = Uuid::new_v4();
		let task_pod = Uuid::new_v4();
		let task_layer = Uuid::new_v4();
		let pods = [
			warm(live_warm, "pooled", None),
			warm(stopped_warm, "stopped", None),
			warm(task_pod, "running", Some(task_layer)),
		];
		let snapshot = Snapshot {
			volumes: vec![
				SnapshotVolume {
					task_layer_id: Some(live_warm),
					claim_uid: "warm-live-claim".into(),
					bytes: Some(1 << 30),
				},
				SnapshotVolume {
					task_layer_id: Some(stopped_warm),
					claim_uid: "warm-stopped-claim".into(),
					bytes: Some(1 << 30),
				},
				SnapshotVolume {
					task_layer_id: Some(task_pod),
					claim_uid: "task-pod-id-claim".into(),
					bytes: Some(1 << 30),
				},
			],
			..Default::default()
		};
		let mut orphans = HashMap::new();
		assert_eq!(
			note_orphans(&mut orphans, unowned_volumes(&snapshot, &pods, &[]), now).0,
			0
		);
		let (overdue, newly) = note_orphans(
			&mut orphans,
			unowned_volumes(&snapshot, &pods, &[]),
			now + ORPHAN_VOLUME_GRACE,
		);
		let warned: Vec<&str> = newly.iter().map(|v| v.claim_uid.as_str()).collect();
		assert_eq!(overdue, 2);
		assert_eq!(warned, ["warm-stopped-claim", "task-pod-id-claim"]);
	}
}
