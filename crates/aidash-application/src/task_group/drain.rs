//! Surviving cleanup owner and generation-fenced drain barrier (ADR 0234).
use std::{
	collections::HashMap,
	sync::{
		Arc, Mutex, Weak,
		atomic::{AtomicU64, Ordering},
	},
};
use tokio::{sync::watch, task::AbortHandle};

static NEXT_SUPERVISOR_ID: AtomicU64 = AtomicU64::new(1);

/// Whether an isolated child is hard-aborted on cancellation or allowed to run
/// its cooperative async cleanup before releasing its supervisor lease.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CancelPolicy {
	/// Abort the spawned Tokio task when cancelled; the drain barrier stays
	/// held until unwinding and synchronous `Drop` complete.
	#[default]
	AbortTask,
	/// Signal [`CancelSignal`] without hard-aborting so async cleanup runs to
	/// completion before releasing the drain barrier.
	/// [`DrainSupervisor::force_abort_and_drain`] still hard-aborts.
	AwaitCleanup,
}

/// Optional surviving cleanup owner attached to a non-cancellable isolated
/// child task. Cooperative async cleanup requires the cancellable overloads
/// that deliver [`CancelSignal`] to the child closure.
#[derive(Debug, Clone, Default)]
pub enum CleanupOwner {
	/// Abort on parent drop. The child shares the parent's disposal hold, so a
	/// supervisor that drains the parent waits for the child as well.
	#[default]
	None,
	/// Register with `supervisor` and hard-abort on cancellation; the barrier
	/// waits until unwinding and `Drop` finish.
	AbortUnder(DrainSupervisor),
}

impl CleanupOwner {
	pub(super) fn supervisor(&self) -> Option<&DrainSupervisor> {
		match self {
			Self::None => None,
			Self::AbortUnder(supervisor) => Some(supervisor),
		}
	}
}

/// Proof that every child registered under `supervisor_id` generation
/// `generation` has completed cleanup, released its [`ChildLease`], and that
/// admission for that generation is sealed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DrainedGeneration {
	supervisor_id: u64,
	generation: u64,
}

impl DrainedGeneration {
	pub fn supervisor_id(self) -> u64 {
		self.supervisor_id
	}

	pub fn generation(self) -> u64 {
		self.generation
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum DrainError {
	#[error("supervisor generation {generation} is draining and refuses new children")]
	Draining { generation: u64 },
	#[error("the service is draining and refuses new background tasks")]
	ServiceDraining,
	#[error("drain fence supervisor mismatch: expected {expected}, got {actual}")]
	SupervisorMismatch { expected: u64, actual: u64 },
	#[error("drain fence generation mismatch: expected {expected}, got {actual}")]
	GenerationMismatch { expected: u64, actual: u64 },
	#[error("supervisor generation {generation} is not sealed and drained")]
	NotDrained { generation: u64 },
	#[error("supervisor generation {generation} already advanced to its single successor")]
	AlreadyAdvanced { generation: u64 },
	#[error("supervisor generation overflow")]
	GenerationOverflow,
}

/// Cooperative cancellation signal passed to children registered through the
/// cancellable overloads (`try_spawn_isolated_cancellable`,
/// `TaskGroup::try_spawn_cancellable`).
#[derive(Debug, Clone)]
pub struct CancelSignal {
	receiver: watch::Receiver<bool>,
}

impl CancelSignal {
	pub(super) fn pair() -> (watch::Sender<bool>, Self) {
		let (sender, receiver) = watch::channel(false);
		(sender, Self { receiver })
	}

	/// Returns `true` if cancellation has been requested by the parent or
	/// supervisor.
	pub fn is_cancelled(&self) -> bool {
		*self.receiver.borrow()
	}

	/// Wait until cancellation is requested, or return immediately if it
	/// already was. If all senders drop, treats the signal as cancelled.
	pub async fn cancelled(&mut self) {
		loop {
			if *self.receiver.borrow_and_update() {
				return;
			}
			if self.receiver.changed().await.is_err() {
				return;
			}
		}
	}
}

struct Entry {
	abort: Option<AbortHandle>,
	cancel: watch::Sender<bool>,
	policy: CancelPolicy,
	cancel_requested: bool,
	force_abort_requested: bool,
}

struct Inner {
	sealed: bool,
	advanced: bool,
	entries: HashMap<u64, Entry>,
}

struct DrainState {
	supervisor_id: u64,
	generation: u64,
	next_id: AtomicU64,
	inner: Mutex<Inner>,
	active_tx: watch::Sender<usize>,
}

impl DrainState {
	fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
		self.inner
			.lock()
			.unwrap_or_else(|poisoned| poisoned.into_inner())
	}

	fn remove(&self, id: u64) {
		let mut inner = self.lock();
		if inner.entries.remove(&id).is_some() {
			// Update the watch count under the mutex so transitions are ordered
			// and drain waiters never miss the final zero.
			self.active_tx.send_replace(inner.entries.len());
		}
	}
}

struct LeaseInner {
	state: Arc<DrainState>,
	id: u64,
}

impl Drop for LeaseInner {
	fn drop(&mut self) {
		self.state.remove(self.id);
	}
}

/// Reference-counted lease held by a spawned child task and any in-flight
/// physical database disposals started by that child. Dropping the final
/// handle releases the child's slot in [`DrainSupervisor`].
#[derive(Clone)]
pub struct DisposalHold {
	_inner: Arc<LeaseInner>,
	_parent: Option<Box<DisposalHold>>,
}

impl std::fmt::Debug for DisposalHold {
	fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		formatter
			.debug_struct("DisposalHold")
			.field("supervisor_id", &self._inner.state.supervisor_id)
			.field("generation", &self._inner.state.generation)
			.field("child_id", &self._inner.id)
			.field("has_parent", &self._parent.is_some())
			.finish()
	}
}

/// Lease held as the final field of `LeaseGuardFuture` so it drops only after
/// the child future and any captured guards drop, even before the first poll.
/// Physical disposal holders may clone a [`DisposalHold`] through
/// [`current_disposal_hold`] to keep the drain barrier held until backend
/// rollback acknowledgement completes.
pub(super) struct ChildLease {
	inner: Arc<LeaseInner>,
}

impl ChildLease {
	pub(super) fn hold(&self) -> DisposalHold {
		DisposalHold {
			_inner: Arc::clone(&self.inner),
			_parent: None,
		}
	}

	pub(super) fn hold_with_parent(&self, parent: DisposalHold) -> DisposalHold {
		DisposalHold {
			_inner: Arc::clone(&self.inner),
			_parent: Some(Box::new(parent)),
		}
	}
}

impl DisposalHold {
	/// Clone the chained ancestor hold, if any, so a child registered under the
	/// same supervisor preserves ancestor barriers across nested bridges.
	pub(super) fn inherited_parent(&self) -> Option<DisposalHold> {
		self._parent.as_deref().cloned()
	}

	/// The same hold, which does not keep the barrier closed by itself.
	pub(super) fn downgrade(&self) -> WeakHold {
		WeakHold {
			inner: Arc::downgrade(&self._inner),
			parent: self
				._parent
				.as_deref()
				.map(|parent| Box::new(parent.downgrade())),
		}
	}
}

/// A [`DisposalHold`] that names its task without holding it.
#[derive(Clone)]
pub(super) struct WeakHold {
	inner: Weak<LeaseInner>,
	parent: Option<Box<WeakHold>>,
}

impl WeakHold {
	/// `None` once the last holder of the task's lease is gone.
	pub(super) fn upgrade(&self) -> Option<DisposalHold> {
		Some(DisposalHold {
			_inner: self.inner.upgrade()?,
			_parent: match &self.parent {
				Some(parent) => Some(Box::new(parent.upgrade()?)),
				None => None,
			},
		})
	}
}

tokio::task_local! {
	static ACTIVE_HOLD: Option<DisposalHold>;
	static ACTIVE_SUPERVISOR: DrainSupervisor;
}

pub(super) async fn with_active_context<F: std::future::Future>(
	supervisor: Option<DrainSupervisor>,
	hold: Option<DisposalHold>,
	work: F,
) -> F::Output {
	let work = async move {
		match hold {
			Some(hold) => held_by(Some(hold), work).await,
			None => work.await,
		}
	};
	match supervisor {
		Some(supervisor) => ACTIVE_SUPERVISOR.scope(supervisor, work).await,
		None => work.await,
	}
}

/// Run `work` with `hold` as the current one, or with none.
pub(super) async fn held_by<F: std::future::Future>(
	hold: Option<DisposalHold>,
	work: F,
) -> F::Output {
	ACTIVE_HOLD.scope(hold, work).await
}

/// Returns `true` when the current task runs under a [`DrainSupervisor`] lease.
pub fn has_disposal_hold() -> bool {
	current_disposal_hold().is_some()
}

/// Clone the current child task's [`DisposalHold`] so an in-flight physical
/// disposal keeps the supervisor barrier held after the child future drops.
pub fn current_disposal_hold() -> Option<DisposalHold> {
	ACTIVE_HOLD.try_with(Clone::clone).ok().flatten()
}

/// Return the surviving [`DrainSupervisor`] governing the current task so
/// nested bridges register with the enclosing worker/step owner instead of
/// creating throwaway local supervisors (ADR 0234, #1967, #1992).
pub fn current_drain_supervisor() -> Option<DrainSupervisor> {
	ACTIVE_SUPERVISOR.try_with(Clone::clone).ok()
}

/// Monotonic committed-claim state for one Run.
pub struct RunSlot {
	supervisor: DrainSupervisor,
	claimed_revision: Option<i64>,
	claimed_token: Option<uuid::Uuid>,
	claimed_at: tokio::time::Instant,
}

/// How long an idle Run keeps its slot. Its highest claimed revision stays in
/// [`Runs::retired`] after that.
const IDLE_SLOT: std::time::Duration = std::time::Duration::from_secs(60 * 60);

/// The slots of the Runs this process executes, and what must outlive them.
#[derive(Default)]
struct Runs {
	slots: HashMap<uuid::Uuid, Arc<tokio::sync::Mutex<RunSlot>>>,
	/// The highest revision claimed for each Run without a slot. An older claim
	/// stays refused however late it arrives, so an entry leaves only for a new
	/// slot of its Run; it is a few bytes for each Run executed since the
	/// process started.
	retired: HashMap<uuid::Uuid, i64>,
}

impl RunSlot {
	fn new(claimed_revision: Option<i64>) -> Self {
		Self {
			supervisor: DrainSupervisor::new(1),
			claimed_revision,
			claimed_token: None,
			claimed_at: tokio::time::Instant::now(),
		}
	}
}

/// Proof that `(claim_revision, claim_token)` won monotonic admission on a Run.
/// Carried from the outer claim boundary (`Harness::advance_leased` /
/// `failure_once`) straight into `keepalive` so `keepalive` never re-drains or
/// supersedes a newer live generation (ADR 0234, #1967).
#[derive(Clone)]
pub struct AdmittedRun {
	slot: Arc<tokio::sync::Mutex<RunSlot>>,
	supervisor: DrainSupervisor,
	claim_revision: i64,
	claim_token: uuid::Uuid,
}

impl AdmittedRun {
	pub fn supervisor(&self) -> &DrainSupervisor {
		&self.supervisor
	}

	pub fn claim_revision(&self) -> i64 {
		self.claim_revision
	}

	pub fn claim_token(&self) -> uuid::Uuid {
		self.claim_token
	}

	/// Drain and advance this slot only if it still holds this admitted
	/// supervisor instance, leaving `claimed_revision` and `claimed_token`
	/// intact so a delayed older claim can never overtake it later.
	pub async fn drain_if_current(&self) {
		let mut guard = self.slot.lock().await;
		if guard.supervisor.same_instance(&self.supervisor) {
			let drained = guard.supervisor.abort_and_drain().await;
			let next = guard
				.supervisor
				.next_generation(drained)
				.expect("run slot advances once after draining");
			guard.supervisor = next;
		}
	}
}

/// Per-Run, per-service, and per-slot registry of surviving [`DrainSupervisor`]
/// slots shared across execution generations within a process (ADR 0234, #1967).
pub struct RunDrains {
	runs: Mutex<Runs>,
	services: Mutex<HashMap<&'static str, Arc<tokio::sync::Mutex<DrainSupervisor>>>>,
	slots: Mutex<HashMap<usize, Arc<tokio::sync::Mutex<DrainSupervisor>>>>,
	worker: std::sync::LazyLock<Arc<tokio::sync::Mutex<DrainSupervisor>>>,
}

impl Default for RunDrains {
	fn default() -> Self {
		Self::new()
	}
}

impl RunDrains {
	pub fn new() -> Self {
		Self {
			runs: Mutex::default(),
			services: Mutex::new(HashMap::new()),
			slots: Mutex::new(HashMap::new()),
			worker: std::sync::LazyLock::new(|| {
				Arc::new(tokio::sync::Mutex::new(DrainSupervisor::new(1)))
			}),
		}
	}

	fn run_slot(&self, run: uuid::Uuid) -> Arc<tokio::sync::Mutex<RunSlot>> {
		let mut runs = self
			.runs
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner);
		let Runs { slots, retired } = &mut *runs;
		slots.retain(|id, slot| {
			if *id == run || Arc::strong_count(slot) > 1 {
				return true;
			}
			let Ok(state) = slot.try_lock() else {
				return true;
			};
			if state.supervisor.is_draining()
				|| state.supervisor.active_count() > 0
				|| state.claimed_at.elapsed() < IDLE_SLOT
			{
				return true;
			}
			if let Some(revision) = state.claimed_revision {
				retired.insert(*id, revision);
			}
			false
		});
		slots
			.entry(run)
			.or_insert_with(|| {
				Arc::new(tokio::sync::Mutex::new(RunSlot::new(retired.remove(&run))))
			})
			.clone()
	}

	/// Atomically admit `(claim_revision, claim_token)` for `run` only if
	/// `claim_revision` strictly advances past the last admitted claim. A stale
	/// or duplicate entrant returns `None` immediately without sealing or
	/// aborting the live supervisor. A genuinely newer claim waits for the
	/// prior generation's physical database disposal before returning.
	pub async fn try_claim_run(
		&self,
		run: uuid::Uuid,
		claim_revision: i64,
		claim_token: uuid::Uuid,
	) -> Option<AdmittedRun> {
		let slot = self.run_slot(run);
		let mut guard = slot.lock().await;
		if guard
			.claimed_revision
			.is_some_and(|current| claim_revision <= current)
		{
			return None;
		}
		let drained = guard.supervisor.abort_and_drain().await;
		let next = guard
			.supervisor
			.next_generation(drained)
			.expect("run slot advances once after draining");
		guard.supervisor = next.clone();
		guard.claimed_revision = Some(claim_revision);
		guard.claimed_token = Some(claim_token);
		guard.claimed_at = tokio::time::Instant::now();
		Some(AdmittedRun {
			slot: Arc::clone(&slot),
			supervisor: next,
			claim_revision,
			claim_token,
		})
	}

	/// Snapshot the current supervisor registered for `run`, without modifying
	/// or draining the slot (used by tests to inspect active counts).
	pub async fn current_run_supervisor(&self, run: uuid::Uuid) -> Option<DrainSupervisor> {
		let slot = self
			.runs
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner)
			.slots
			.get(&run)
			.cloned()?;
		let guard = slot.lock().await;
		Some(guard.supervisor.clone())
	}

	/// Surviving supervisor slot for a named process-level background service
	/// (for example `"activation"` or `"terminal_delivery"`).
	pub fn service_slot(&self, name: &'static str) -> Arc<tokio::sync::Mutex<DrainSupervisor>> {
		let mut map = self
			.services
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner);
		map.entry(name)
			.or_insert_with(|| Arc::new(tokio::sync::Mutex::new(DrainSupervisor::new(1))))
			.clone()
	}

	/// Surviving supervisor slot isolated to one activation worker slot so
	/// aborting or replacing one slot never aborts its siblings.
	pub fn worker_slot_for(&self, slot: usize) -> Arc<tokio::sync::Mutex<DrainSupervisor>> {
		let mut map = self
			.slots
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner);
		map.entry(slot)
			.or_insert_with(|| Arc::new(tokio::sync::Mutex::new(DrainSupervisor::new(1))))
			.clone()
	}

	/// Surviving supervisor slot for worker-level background loops.
	pub fn worker_slot(&self) -> Arc<tokio::sync::Mutex<DrainSupervisor>> {
		Arc::clone(&self.worker)
	}

	/// Drain and advance every currently tracked service, activation slot,
	/// worker, and Run supervisor so runtime shutdown waits for physical
	/// database disposal across all surviving owners. Preserves each Run
	/// slot's monotonic `claimed_revision` / `claimed_token`.
	pub async fn drain_all(&self) {
		let mut plain = Vec::new();
		plain.extend(
			self.services
				.lock()
				.unwrap_or_else(std::sync::PoisonError::into_inner)
				.values()
				.cloned(),
		);
		plain.extend(
			self.slots
				.lock()
				.unwrap_or_else(std::sync::PoisonError::into_inner)
				.values()
				.cloned(),
		);
		plain.push(self.worker_slot());
		let runs: Vec<_> = self
			.runs
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner)
			.slots
			.values()
			.cloned()
			.collect();
		for slot in plain {
			let _ = Self::drain_and_advance(&slot).await;
		}
		for slot in runs {
			let mut guard = slot.lock().await;
			let drained = guard.supervisor.abort_and_drain().await;
			let next = guard
				.supervisor
				.next_generation(drained)
				.expect("run slot advances once after draining");
			guard.supervisor = next;
		}
	}

	/// Abort and drain the slot's current generation until every child and
	/// in-flight physical disposal completes, then advance to the next open
	/// generation.
	pub async fn drain_and_advance(
		slot: &Arc<tokio::sync::Mutex<DrainSupervisor>>,
	) -> DrainSupervisor {
		let mut guard = slot.lock().await;
		let drained = guard.abort_and_drain().await;
		let next = guard
			.next_generation(drained)
			.expect("drain slot advances once after draining");
		*guard = next.clone();
		next
	}

	/// Drain and advance `slot` only if it still holds `expected`, preventing
	/// a late exit from a prior generation from sealing its successor.
	pub async fn drain_if_current(
		slot: &Arc<tokio::sync::Mutex<DrainSupervisor>>,
		expected: &DrainSupervisor,
	) {
		let mut guard = slot.lock().await;
		if guard.same_instance(expected) {
			let drained = guard.abort_and_drain().await;
			let next = guard
				.next_generation(drained)
				.expect("drain slot advances once after draining");
			*guard = next;
		}
	}
}

/// Surviving cleanup owner that outlives a cancelled parent future.
///
/// Register non-cancellable children via [`CleanupOwner::AbortUnder`] or
/// cooperative children via the `*_cancellable` spawn overloads. When a parent
/// is cancelled or withdrawn, [`Self::abort_and_drain`] or [`Self::drain`]
/// seals this generation against new admissions and waits until every admitted
/// child completes rollback and drops its lease before issuing a
/// [`DrainedGeneration`] proof bound to this supervisor instance.
#[derive(Clone)]
pub struct DrainSupervisor {
	state: Arc<DrainState>,
}

impl std::fmt::Debug for DrainSupervisor {
	fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		formatter
			.debug_struct("DrainSupervisor")
			.field("supervisor_id", &self.state.supervisor_id)
			.field("generation", &self.state.generation)
			.field("active_count", &self.active_count())
			.field("draining", &self.is_draining())
			.finish()
	}
}

impl DrainSupervisor {
	/// Returns `true` when both handles refer to the same supervisor instance
	/// and generation.
	pub fn same_instance(&self, other: &Self) -> bool {
		Arc::ptr_eq(&self.state, &other.state)
	}

	/// Create a new open supervisor generation with a unique instance identity.
	pub fn new(generation: u64) -> Self {
		let supervisor_id = NEXT_SUPERVISOR_ID.fetch_add(1, Ordering::Relaxed);
		let (active_tx, _) = watch::channel(0);
		Self {
			state: Arc::new(DrainState {
				supervisor_id,
				generation,
				next_id: AtomicU64::new(1),
				inner: Mutex::new(Inner {
					sealed: false,
					advanced: false,
					entries: HashMap::new(),
				}),
				active_tx,
			}),
		}
	}

	pub fn supervisor_id(&self) -> u64 {
		self.state.supervisor_id
	}

	pub fn generation(&self) -> u64 {
		self.state.generation
	}

	pub fn active_count(&self) -> usize {
		self.state.lock().entries.len()
	}

	pub fn is_draining(&self) -> bool {
		self.state.lock().sealed
	}

	/// Register a child before spawning it so `drain()` can never return early
	/// in the gap between admission and `tokio::spawn`.
	pub(super) fn register(
		&self,
		policy: CancelPolicy,
	) -> Result<(u64, ChildLease, watch::Sender<bool>, CancelSignal), DrainError> {
		let (cancel_tx, cancel_signal) = CancelSignal::pair();
		let mut inner = self.state.lock();
		if inner.sealed {
			return Err(DrainError::Draining {
				generation: self.state.generation,
			});
		}
		let id = self.state.next_id.fetch_add(1, Ordering::Relaxed);
		inner.entries.insert(
			id,
			Entry {
				abort: None,
				cancel: cancel_tx.clone(),
				policy,
				cancel_requested: false,
				force_abort_requested: false,
			},
		);
		self.state.active_tx.send_replace(inner.entries.len());
		let lease = ChildLease {
			inner: Arc::new(LeaseInner {
				state: Arc::clone(&self.state),
				id,
			}),
		};
		Ok((id, lease, cancel_tx, cancel_signal))
	}

	/// Attach the spawned task's `AbortHandle`. If cancellation or force-abort
	/// raced ahead of attachment, apply it immediately.
	pub(super) fn attach_abort(&self, id: u64, abort: AbortHandle) {
		let to_abort = {
			let mut inner = self.state.lock();
			let Some(entry) = inner.entries.get_mut(&id) else {
				return;
			};
			let should_abort = entry.force_abort_requested
				|| (entry.cancel_requested && entry.policy == CancelPolicy::AbortTask);
			entry.abort = Some(abort.clone());
			should_abort.then_some(abort)
		};
		if let Some(handle) = to_abort {
			handle.abort();
		}
	}

	/// Request cancellation for one child, honoring its [`CancelPolicy`].
	pub(super) fn cancel_child(&self, id: u64) {
		let to_abort = {
			let mut inner = self.state.lock();
			let Some(entry) = inner.entries.get_mut(&id) else {
				return;
			};
			entry.cancel_requested = true;
			let _ = entry.cancel.send_replace(true);
			(entry.policy == CancelPolicy::AbortTask)
				.then(|| entry.abort.clone())
				.flatten()
		};
		if let Some(handle) = to_abort {
			handle.abort();
		}
	}

	/// Seal this generation and request cancellation for all admitted children
	/// (hard-aborting `AbortTask` children and signalling `AwaitCleanup`
	/// children without killing their cleanup).
	pub fn request_cancel_all(&self) {
		let to_abort = {
			let mut inner = self.state.lock();
			inner.sealed = true;
			let mut handles = Vec::new();
			for entry in inner.entries.values_mut() {
				entry.cancel_requested = true;
				let _ = entry.cancel.send_replace(true);
				if entry.policy == CancelPolicy::AbortTask
					&& let Some(handle) = &entry.abort
				{
					handles.push(handle.clone());
				}
			}
			handles
		};
		for handle in to_abort {
			handle.abort();
		}
	}

	/// Seal this generation and hard-abort every admitted child, including
	/// children registered with [`CancelPolicy::AwaitCleanup`].
	pub fn force_abort_all(&self) {
		let to_abort = {
			let mut inner = self.state.lock();
			inner.sealed = true;
			let mut handles = Vec::new();
			for entry in inner.entries.values_mut() {
				entry.cancel_requested = true;
				entry.force_abort_requested = true;
				let _ = entry.cancel.send_replace(true);
				if let Some(handle) = &entry.abort {
					handles.push(handle.clone());
				}
			}
			handles
		};
		for handle in to_abort {
			handle.abort();
		}
	}

	/// Wait until every admitted child finishes cleanup and drops its lease,
	/// then atomically seal admission before returning the proof so no later
	/// admission can slip past the fence.
	pub async fn drain(&self) -> DrainedGeneration {
		let mut rx = self.state.active_tx.subscribe();
		loop {
			if *rx.borrow_and_update() == 0 {
				let mut inner = self.state.lock();
				if inner.entries.is_empty() {
					inner.sealed = true;
					return DrainedGeneration {
						supervisor_id: self.state.supervisor_id,
						generation: self.state.generation,
					};
				}
				continue;
			}
			if rx.changed().await.is_err() {
				let mut inner = self.state.lock();
				if inner.entries.is_empty() {
					inner.sealed = true;
					return DrainedGeneration {
						supervisor_id: self.state.supervisor_id,
						generation: self.state.generation,
					};
				}
			}
		}
	}

	/// Seal admission, cancel/abort all admitted children according to their
	/// [`CancelPolicy`], and await full cleanup before returning the drain
	/// fence proof.
	pub async fn abort_and_drain(&self) -> DrainedGeneration {
		self.request_cancel_all();
		self.drain().await
	}

	/// Seal admission, hard-abort all admitted children (including
	/// `AwaitCleanup` children), and await full cleanup.
	pub async fn force_abort_and_drain(&self) -> DrainedGeneration {
		self.force_abort_all();
		self.drain().await
	}

	/// Advance to the single successor generation only after proving this exact
	/// supervisor instance has sealed admission and drained completely.
	pub fn next_generation(&self, drained: DrainedGeneration) -> Result<Self, DrainError> {
		let mut inner = self.state.lock();
		if drained.supervisor_id != self.state.supervisor_id {
			return Err(DrainError::SupervisorMismatch {
				expected: self.state.supervisor_id,
				actual: drained.supervisor_id,
			});
		}
		if drained.generation != self.state.generation {
			return Err(DrainError::GenerationMismatch {
				expected: self.state.generation,
				actual: drained.generation,
			});
		}
		if !inner.sealed || !inner.entries.is_empty() {
			return Err(DrainError::NotDrained {
				generation: self.state.generation,
			});
		}
		if inner.advanced {
			return Err(DrainError::AlreadyAdvanced {
				generation: self.state.generation,
			});
		}
		let next = self
			.state
			.generation
			.checked_add(1)
			.ok_or(DrainError::GenerationOverflow)?;
		inner.advanced = true;
		Ok(Self::new(next))
	}
}
