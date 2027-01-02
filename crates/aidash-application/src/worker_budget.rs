//! Process-wide working-memory and disk-spool budgets (ADR 0246, ADR 0146, ADR 0153).
//!
//! Protects 1 GiB / 64-slot worker pods from concurrent OOM and `/tmp` exhaustion:
//! - [`WorkingMemoryBudget`] bounds non-streaming working memory across all worker
//!   slots, auxiliary calls, SSE assembly, and background jobs. Callers holding DB
//!   connections or authority locks MUST use [`WorkingMemoryBudget::try_acquire`]
//!   and release-and-readmit rather than blocking (anti-deadlock invariant).
//! - [`WorkerSpool`] manages a dedicated disk-backed spool directory
//!   (`AIDASH_WORKER_SPOOL_DIR`, `AIDASH_WORKER_SPOOL_MAX_BYTES`) for pre-egress
//!   verification of mutable/inline/transcoded media, disk-backed audio transcoding,
//!   and zero-RAM in-flight request captures.
use crate::{Error, Result};
use std::{
	collections::{BTreeMap, VecDeque},
	fs,
	io::{self, Write},
	path::{Path, PathBuf},
	sync::{
		Arc, Mutex, MutexGuard, PoisonError,
		atomic::{AtomicBool, AtomicU64, Ordering},
	},
	time::Instant,
};
use tokio::sync::Notify;
use uuid::Uuid;

/// Prefix owned exclusively by this worker process inside its private spool directory.
pub const SPOOL_FILE_PREFIX: &str = "aidash-spool-";

/// Initial non-streaming working-memory reservation per admitted Run step (4 MiB).
///
/// Sized for safe metadata loading and baseline step context inside a 1 GiB pod
/// while leaving headroom for runtime overhead, streaming buffers (~128 KiB per
/// active media stream target hypothesis), and concurrent auxiliary calls.
/// Concrete values should be tuned from live cgroup/RSS measurements (ADR 0246).
pub const STEP_INITIAL_MEMORY_BYTES: u64 = 4 * 1024 * 1024;

/// Default process-wide working-memory budget (512 MiB) when neither
/// `AIDASH_WORKER_MEMORY_BUDGET_BYTES` nor a smaller cgroup limit is present.
///
/// Protects half of a 1 GiB worker pod limit for Tokio, TLS, DB pools, and
/// allocator overhead while bounding all non-streaming working memory (ADR 0146).
pub const DEFAULT_WORKING_MEMORY_BYTES: u64 = 512 * 1024 * 1024;

/// Minimum share (50%) of a detected container cgroup memory limit reserved for
/// working memory if no explicit `AIDASH_WORKER_MEMORY_BUDGET_BYTES` override is set.
const CGROUP_WORKING_MEMORY_PERCENT: u64 = 50;

/// Minimum usable working-memory ceiling so startup never produces zero steps.
const MIN_WORKING_MEMORY_BYTES: u64 = STEP_INITIAL_MEMORY_BYTES;

// Task-local flag set when the current task holds a DB connection or authority lock.
// Used to detect and refuse blocking waits that could cause hold-and-wait deadlocks.
tokio::task_local! {
	static HOLDING_DB_OR_AUTHORITY: bool;
}

/// Execute `future` while marking the task as holding a DB connection or authority lock.
/// Blocking memory/spool waits inside this scope fail fast with
/// [`BudgetRefusal::NeedsReleaseAndReadmit`] instead of deadlocking.
pub async fn with_held_lock<F: std::future::Future>(future: F) -> F::Output {
	HOLDING_DB_OR_AUTHORITY.scope(true, future).await
}

/// Whether the current task is known to hold a DB connection or authority lock.
pub fn is_holding_lock() -> bool {
	HOLDING_DB_OR_AUTHORITY
		.try_with(|held| *held)
		.unwrap_or(false)
}

/// Typed refusal returned by [`WorkingMemoryBudget`] and [`WorkerSpool`] (ADR 0146).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BudgetRefusal {
	#[error(
		"{resource}: single operation requires {requested} bytes, which exceeds the process-wide limit of {ceiling} bytes"
	)]
	ExceedsCeiling {
		resource: &'static str,
		requested: u64,
		ceiling: u64,
	},
	#[error(
		"{resource}: cannot wait for {requested} bytes (used {used}/{ceiling} bytes, reason: {reason}) while holding DB connections or authority locks; release held resources and re-admit"
	)]
	NeedsReleaseAndReadmit {
		resource: &'static str,
		requested: u64,
		used: u64,
		ceiling: u64,
		reason: &'static str,
	},
	#[error(
		"{resource}: insufficient capacity for {requested} bytes (used {used}/{ceiling} bytes, reason: {reason})"
	)]
	Exhausted {
		resource: &'static str,
		requested: u64,
		used: u64,
		ceiling: u64,
		reason: &'static str,
	},
	#[error(
		"{resource}: spool storage is disabled or not configured (set AIDASH_WORKER_SPOOL_DIR and AIDASH_WORKER_SPOOL_MAX_BYTES)"
	)]
	SpoolDisabled { resource: &'static str },
	#[error("{resource}: filesystem reported ENOSPC while writing {requested} bytes")]
	NoSpace {
		resource: &'static str,
		requested: u64,
	},
}

impl From<BudgetRefusal> for Error {
	fn from(refusal: BudgetRefusal) -> Self {
		match refusal {
			BudgetRefusal::ExceedsCeiling { .. } => Error::Invalid(refusal.to_string()),
			BudgetRefusal::NeedsReleaseAndReadmit { .. }
			| BudgetRefusal::Exhausted { .. }
			| BudgetRefusal::SpoolDisabled { .. }
			| BudgetRefusal::NoSpace { .. } => Error::Unavailable(refusal.to_string()),
		}
	}
}

/// Snapshot of a process-wide budget for diagnostics and metrics (ADR 0146).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BudgetSnapshot {
	pub used_bytes: u64,
	pub ceiling_bytes: u64,
	pub waiting_count: usize,
	pub waiters_by_reason: BTreeMap<String, usize>,
	pub per_workspace_used: BTreeMap<String, u64>,
}

#[derive(Debug)]
struct Waiter {
	id: u64,
	workspace: String,
	requested: u64,
	reason: &'static str,
	granted: bool,
}

#[derive(Debug, Default)]
struct BudgetState {
	used_bytes: u64,
	per_workspace_used: BTreeMap<String, u64>,
	waiters: VecDeque<Waiter>,
	next_waiter_id: u64,
}

impl BudgetState {
	fn snapshot(&self, ceiling_bytes: u64) -> BudgetSnapshot {
		let mut waiters_by_reason: BTreeMap<String, usize> = BTreeMap::new();
		for waiter in self.waiters.iter().filter(|w| !w.granted) {
			*waiters_by_reason
				.entry(waiter.reason.to_owned())
				.or_default() += 1;
		}
		BudgetSnapshot {
			used_bytes: self.used_bytes,
			ceiling_bytes,
			waiting_count: waiters_by_reason.values().sum(),
			waiters_by_reason,
			per_workspace_used: self.per_workspace_used.clone(),
		}
	}

	fn try_grant(&mut self, ceiling: u64, workspace: &str, bytes: u64) -> bool {
		let Some(next) = self.used_bytes.checked_add(bytes) else {
			return false;
		};
		if next > ceiling {
			return false;
		}
		self.used_bytes = next;
		*self
			.per_workspace_used
			.entry(workspace.to_owned())
			.or_default() += bytes;
		true
	}

	fn release(&mut self, workspace: &str, bytes: u64) {
		self.used_bytes = self.used_bytes.saturating_sub(bytes);
		if let Some(entry) = self.per_workspace_used.get_mut(workspace) {
			*entry = entry.saturating_sub(bytes);
			if *entry == 0 {
				self.per_workspace_used.remove(workspace);
			}
		}
	}

	/// Reassign held bytes between Workspaces without changing global usage.
	fn transfer(&mut self, from: &str, to: &str, bytes: u64) {
		let used = self.used_bytes;
		self.release(from, bytes);
		self.used_bytes = used;
		*self.per_workspace_used.entry(to.to_owned()).or_default() += bytes;
	}

	/// Wake waiting operations fairly by preferring the Workspace currently holding
	/// the fewest bytes (anti-starvation), breaking ties in FIFO arrival order.
	fn wake_eligible(&mut self, ceiling: u64) -> bool {
		let mut woke = false;
		loop {
			let mut best_idx = None;
			let mut best_used = u64::MAX;
			for (idx, waiter) in self.waiters.iter().enumerate() {
				if waiter.granted {
					continue;
				}
				if self
					.used_bytes
					.checked_add(waiter.requested)
					.is_some_and(|next| next <= ceiling)
				{
					let workspace_used = self
						.per_workspace_used
						.get(&waiter.workspace)
						.copied()
						.unwrap_or(0);
					if workspace_used < best_used {
						best_used = workspace_used;
						best_idx = Some(idx);
					}
				}
			}
			let Some(idx) = best_idx else {
				break;
			};
			let (workspace, requested) = {
				let waiter = &mut self.waiters[idx];
				waiter.granted = true;
				(waiter.workspace.clone(), waiter.requested)
			};
			let granted = self.try_grant(ceiling, &workspace, requested);
			debug_assert!(granted);
			woke = true;
		}
		woke
	}
}

/// Process-wide working-memory budget shared by Step Admission, auxiliary calls,
/// streaming buffers, SSE assembly, and worker background jobs (ADR 0246).
#[derive(Debug)]
pub struct WorkingMemoryBudget {
	ceiling_bytes: u64,
	report_metrics: bool,
	state: Mutex<BudgetState>,
	notify: Notify,
}

impl WorkingMemoryBudget {
	pub fn new(ceiling_bytes: u64) -> Arc<Self> {
		let ceiling = ceiling_bytes.max(1);
		metrics::gauge!("aidash_worker_memory_limit_bytes").set(ceiling as f64);
		metrics::gauge!("aidash_worker_memory_used_bytes").set(0.0);
		Arc::new(Self {
			ceiling_bytes: ceiling,
			report_metrics: true,
			state: Mutex::new(BudgetState::default()),
			notify: Notify::new(),
		})
	}

	/// Build an auxiliary sub-budget (such as the HTTP/ACP half-ceiling cap)
	/// that enforces its own limit without overwriting the process-wide
	/// `aidash_worker_memory_*` gauges.
	pub fn new_sub_budget(ceiling_bytes: u64) -> Arc<Self> {
		Arc::new(Self {
			ceiling_bytes: ceiling_bytes.max(1),
			report_metrics: false,
			state: Mutex::new(BudgetState::default()),
			notify: Notify::new(),
		})
	}

	/// Build the working-memory budget from `AIDASH_WORKER_MEMORY_BUDGET_BYTES`
	/// or half of the detected cgroup memory limit (falling back to 512 MiB).
	pub fn from_env() -> Result<Arc<Self>> {
		let ceiling = match std::env::var("AIDASH_WORKER_MEMORY_BUDGET_BYTES") {
			Ok(raw) if !raw.trim().is_empty() => {
				let parsed = raw.trim().parse::<u64>().map_err(|_| {
					Error::Invalid(
						"AIDASH_WORKER_MEMORY_BUDGET_BYTES must be a positive integer".into(),
					)
				})?;
				if parsed == 0 {
					return Err(Error::Invalid(
						"AIDASH_WORKER_MEMORY_BUDGET_BYTES must be greater than zero".into(),
					));
				}
				parsed
			}
			_ => detect_default_working_memory_bytes(),
		};
		Ok(Self::new(ceiling))
	}

	pub fn ceiling_bytes(&self) -> u64 {
		self.ceiling_bytes
	}

	pub fn step_capacity(&self, per_step_bytes: u64) -> usize {
		if per_step_bytes == 0 {
			return usize::MAX;
		}
		(self.ceiling_bytes / per_step_bytes) as usize
	}

	pub fn snapshot(&self) -> BudgetSnapshot {
		self.lock().snapshot(self.ceiling_bytes)
	}

	/// Non-blocking permit acquisition safe to call while holding DB connections
	/// or authority locks. Never waits.
	pub fn try_acquire(
		self: &Arc<Self>,
		workspace: &str,
		bytes: u64,
		reason: &'static str,
	) -> std::result::Result<MemoryPermit, BudgetRefusal> {
		self.try_acquire_inner(workspace, bytes, reason, true)
	}

	/// Non-blocking acquire probe for multi-resource admission (`StepAdmission`).
	///
	/// Identical to [`Self::try_acquire`] except that transient `Exhausted`
	/// probes do not increment `aidash_worker_memory_refusals_total` before the
	/// caller falls back to fair waiting in [`Self::acquire`].
	pub fn try_acquire_probe(
		self: &Arc<Self>,
		workspace: &str,
		bytes: u64,
		reason: &'static str,
	) -> std::result::Result<MemoryPermit, BudgetRefusal> {
		self.try_acquire_inner(workspace, bytes, reason, false)
	}

	fn try_acquire_inner(
		self: &Arc<Self>,
		workspace: &str,
		bytes: u64,
		reason: &'static str,
		record_exhausted_metric: bool,
	) -> std::result::Result<MemoryPermit, BudgetRefusal> {
		if bytes > self.ceiling_bytes {
			if self.report_metrics {
				metrics::counter!("aidash_worker_memory_refusals_total", "reason" => "exceeds_ceiling")
					.increment(1);
			}
			return Err(BudgetRefusal::ExceedsCeiling {
				resource: "worker_working_memory",
				requested: bytes,
				ceiling: self.ceiling_bytes,
			});
		}
		let mut state = self.lock();
		// If no lower-usage waiter is blocked, allow immediate fast-path grant.
		let my_used = state
			.per_workspace_used
			.get(workspace)
			.copied()
			.unwrap_or(0);
		let fairness_block = state.waiters.iter().any(|w| {
			!w.granted
				&& state
					.per_workspace_used
					.get(&w.workspace)
					.copied()
					.unwrap_or(0) <= my_used
				&& state
					.used_bytes
					.checked_add(w.requested)
					.is_some_and(|next| next <= self.ceiling_bytes)
		});
		if !fairness_block && state.try_grant(self.ceiling_bytes, workspace, bytes) {
			let used = state.used_bytes;
			drop(state);
			if self.report_metrics {
				metrics::gauge!("aidash_worker_memory_used_bytes").set(used as f64);
			}
			return Ok(MemoryPermit::new(self.clone(), workspace.to_owned(), bytes));
		}
		let used = state.used_bytes;
		drop(state);
		if is_holding_lock() {
			if self.report_metrics {
				metrics::counter!("aidash_worker_memory_refusals_total", "reason" => reason)
					.increment(1);
			}
			Err(BudgetRefusal::NeedsReleaseAndReadmit {
				resource: "worker_working_memory",
				requested: bytes,
				used,
				ceiling: self.ceiling_bytes,
				reason,
			})
		} else {
			if record_exhausted_metric && self.report_metrics {
				metrics::counter!("aidash_worker_memory_refusals_total", "reason" => reason)
					.increment(1);
			}
			Err(BudgetRefusal::Exhausted {
				resource: "worker_working_memory",
				requested: bytes,
				used,
				ceiling: self.ceiling_bytes,
				reason,
			})
		}
	}

	/// Acquire a permit, waiting fairly until capacity is available.
	///
	/// Fails fast when `bytes > ceiling_bytes` or when called while holding a
	/// DB connection or authority lock ([`with_held_lock`]).
	pub async fn acquire(
		self: &Arc<Self>,
		workspace: &str,
		bytes: u64,
		reason: &'static str,
	) -> std::result::Result<MemoryPermit, BudgetRefusal> {
		if bytes > self.ceiling_bytes {
			if self.report_metrics {
				metrics::counter!("aidash_worker_memory_refusals_total", "reason" => "exceeds_ceiling")
					.increment(1);
			}
			return Err(BudgetRefusal::ExceedsCeiling {
				resource: "worker_working_memory",
				requested: bytes,
				ceiling: self.ceiling_bytes,
			});
		}
		if is_holding_lock() {
			return self.try_acquire(workspace, bytes, reason);
		}
		let started = Instant::now();
		let waiter_id = {
			let mut state = self.lock();
			let my_used = state
				.per_workspace_used
				.get(workspace)
				.copied()
				.unwrap_or(0);
			let has_waiting = state.waiters.iter().any(|w| {
				!w.granted
					&& state
						.per_workspace_used
						.get(&w.workspace)
						.copied()
						.unwrap_or(0) <= my_used
			});
			if !has_waiting && state.try_grant(self.ceiling_bytes, workspace, bytes) {
				let used = state.used_bytes;
				drop(state);
				if self.report_metrics {
					metrics::gauge!("aidash_worker_memory_used_bytes").set(used as f64);
					metrics::histogram!("aidash_worker_memory_wait_seconds", "reason" => reason)
						.record(started.elapsed().as_secs_f64());
				}
				return Ok(MemoryPermit::new(self.clone(), workspace.to_owned(), bytes));
			}
			let id = state.next_waiter_id;
			state.next_waiter_id = id.wrapping_add(1);
			state.waiters.push_back(Waiter {
				id,
				workspace: workspace.to_owned(),
				requested: bytes,
				reason,
				granted: false,
			});
			id
		};

		// RAII guard ensures cancelled, timed-out, or panicking waiters never leak
		// a queue slot or a granted reservation.
		struct WaiterGuard<'a> {
			budget: &'a Arc<WorkingMemoryBudget>,
			waiter_id: u64,
			workspace: String,
			bytes: u64,
			taken: bool,
		}
		impl Drop for WaiterGuard<'_> {
			fn drop(&mut self) {
				if self.taken {
					return;
				}
				let mut state = self.budget.lock();
				if let Some(pos) = state.waiters.iter().position(|w| w.id == self.waiter_id) {
					let removed = state.waiters.remove(pos).expect("position exists");
					if removed.granted {
						state.release(&self.workspace, self.bytes);
					}
					let woke = state.wake_eligible(self.budget.ceiling_bytes);
					let used = state.used_bytes;
					drop(state);
					if self.budget.report_metrics {
						metrics::gauge!("aidash_worker_memory_used_bytes").set(used as f64);
					}
					if woke {
						self.budget.notify.notify_waiters();
					}
				}
			}
		}

		let mut guard = WaiterGuard {
			budget: self,
			waiter_id,
			workspace: workspace.to_owned(),
			bytes,
			taken: false,
		};

		loop {
			let notified = self.notify.notified();
			tokio::pin!(notified);
			// Register in Notify's waiter list before locking so concurrent
			// `notify_waiters()` calls cannot be missed between unlock and `.await`.
			notified.as_mut().enable();
			{
				let mut state = self.lock();
				if let Some(pos) = state.waiters.iter().position(|w| w.id == waiter_id)
					&& state.waiters[pos].granted
				{
					state.waiters.remove(pos);
					let used = state.used_bytes;
					drop(state);
					guard.taken = true;
					if self.report_metrics {
						metrics::gauge!("aidash_worker_memory_used_bytes").set(used as f64);
						metrics::histogram!("aidash_worker_memory_wait_seconds", "reason" => reason)
							.record(started.elapsed().as_secs_f64());
					}
					return Ok(MemoryPermit::new(self.clone(), workspace.to_owned(), bytes));
				}
			}
			notified.await;
		}
	}

	/// Try to escalate an existing permit to `target_bytes` without blocking.
	/// Returns `NeedsReleaseAndReadmit` when holding a lock or when capacity is busy.
	pub fn try_grow(
		self: &Arc<Self>,
		permit: &mut MemoryPermit,
		target_bytes: u64,
		reason: &'static str,
	) -> std::result::Result<(), BudgetRefusal> {
		let current = permit.total_bytes();
		if target_bytes <= current {
			return Ok(());
		}
		if target_bytes > self.ceiling_bytes {
			if self.report_metrics {
				metrics::counter!("aidash_worker_memory_refusals_total", "reason" => "exceeds_ceiling")
					.increment(1);
			}
			return Err(BudgetRefusal::ExceedsCeiling {
				resource: "worker_working_memory",
				requested: target_bytes,
				ceiling: self.ceiling_bytes,
			});
		}
		let delta = target_bytes - current;
		let extra = self.try_acquire(&permit.workspace, delta, reason)?;
		permit.absorb(extra);
		Ok(())
	}

	fn release(&self, workspace: &str, bytes: u64) {
		let mut state = self.lock();
		state.release(workspace, bytes);
		let woke = state.wake_eligible(self.ceiling_bytes);
		let used = state.used_bytes;
		drop(state);
		if self.report_metrics {
			metrics::gauge!("aidash_worker_memory_used_bytes").set(used as f64);
		}
		if woke {
			self.notify.notify_waiters();
		}
	}

	fn lock(&self) -> MutexGuard<'_, BudgetState> {
		self.state.lock().unwrap_or_else(PoisonError::into_inner)
	}
}

/// RAII working-memory permit supporting sub-allocation for auxiliary calls so
/// a step never double-permits work it already holds capacity for.
#[derive(Debug)]
pub struct MemoryPermit {
	budget: Arc<WorkingMemoryBudget>,
	workspace: String,
	bytes: u64,
	sub_allocated: Arc<AtomicU64>,
	released: bool,
}

impl MemoryPermit {
	fn new(budget: Arc<WorkingMemoryBudget>, workspace: String, bytes: u64) -> Self {
		Self {
			budget,
			workspace,
			bytes,
			sub_allocated: Arc::new(AtomicU64::new(0)),
			released: false,
		}
	}

	pub fn total_bytes(&self) -> u64 {
		self.bytes
	}

	pub fn workspace(&self) -> &str {
		&self.workspace
	}

	/// Borrow `amount` bytes from this permit's existing reservation (preventing
	/// double-permitting for auxiliary calls inside an already-admitted step).
	pub fn try_sub_allocate(&self, amount: u64) -> Option<MemorySubPermit> {
		let mut current = self.sub_allocated.load(Ordering::Acquire);
		loop {
			let next = current.checked_add(amount)?;
			if next > self.bytes {
				return None;
			}
			match self.sub_allocated.compare_exchange_weak(
				current,
				next,
				Ordering::AcqRel,
				Ordering::Acquire,
			) {
				Ok(_) => {
					return Some(MemorySubPermit {
						pool: self.sub_allocated.clone(),
						amount,
					});
				}
				Err(observed) => current = observed,
			}
		}
	}

	/// Absorb an additional non-blocking permit delta into this permit.
	pub fn absorb(&mut self, mut extra: MemoryPermit) {
		debug_assert_eq!(self.workspace, extra.workspace);
		self.bytes = self.bytes.saturating_add(extra.bytes);
		extra.released = true;
	}

	/// Reassign permit accounting from the pre-claim slot label to the claimed Workspace.
	pub fn assign_workspace(&mut self, workspace: String) {
		if self.workspace == workspace {
			return;
		}
		let mut state = self.budget.lock();
		// Move only the per-Workspace share: the bytes stay held, so global usage
		// must not change (the eventual drop releases them exactly once).
		state.transfer(&self.workspace, &workspace, self.bytes);
		self.workspace = workspace;
	}
}

impl Drop for MemoryPermit {
	fn drop(&mut self) {
		if !self.released && self.bytes > 0 {
			self.budget.release(&self.workspace, self.bytes);
		}
	}
}

/// Child allowance borrowed from an existing [`MemoryPermit`] (zero double-counting).
#[derive(Debug)]
pub struct MemorySubPermit {
	pool: Arc<AtomicU64>,
	amount: u64,
}

impl Drop for MemorySubPermit {
	fn drop(&mut self) {
		self.pool.fetch_sub(self.amount, Ordering::AcqRel);
	}
}

/// Detect the container cgroup memory limit on Linux, reserving 50% for working memory.
fn detect_default_working_memory_bytes() -> u64 {
	let raw = fs::read_to_string("/sys/fs/cgroup/memory.max")
		.or_else(|_| fs::read_to_string("/sys/fs/cgroup/memory/memory.limit_in_bytes"))
		.ok();
	if let Some(raw) = raw {
		let trimmed = raw.trim();
		if trimmed != "max"
			&& let Ok(limit) = trimmed.parse::<u64>()
			&& limit < (1_u64 << 50)
		{
			return (limit / 100)
				.saturating_mul(CGROUP_WORKING_MEMORY_PERCENT)
				.max(MIN_WORKING_MEMORY_BYTES);
		}
	}
	DEFAULT_WORKING_MEMORY_BYTES
}

/// Process-wide disk-backed spool volume budget (`AIDASH_WORKER_SPOOL_DIR` &
/// `AIDASH_WORKER_SPOOL_MAX_BYTES`, ADR 0246).
#[derive(Debug)]
pub struct WorkerSpool {
	dir: Option<PathBuf>,
	ceiling_bytes: u64,
	state: Mutex<BudgetState>,
	notify: Notify,
}

impl WorkerSpool {
	/// Create a disabled spool (request falls back to Journal;
	/// sources requiring pre-egress verification fail closed).
	pub fn disabled() -> Arc<Self> {
		metrics::gauge!("aidash_worker_spool_limit_bytes").set(0.0);
		metrics::gauge!("aidash_worker_spool_used_bytes").set(0.0);
		Arc::new(Self {
			dir: None,
			ceiling_bytes: 0,
			state: Mutex::new(BudgetState::default()),
			notify: Notify::new(),
		})
	}

	/// Create and initialize a disk-backed spool directory, removing any stale
	/// files left behind by a crashed previous worker process.
	pub fn new(dir: PathBuf, ceiling_bytes: u64) -> Result<Arc<Self>> {
		if ceiling_bytes == 0 {
			return Err(Error::Invalid(
				"AIDASH_WORKER_SPOOL_MAX_BYTES must be greater than zero".into(),
			));
		}
		fs::create_dir_all(&dir).map_err(|error| {
			Error::Unavailable(format!(
				"cannot create worker spool directory {}: {error}",
				dir.display()
			))
		})?;
		cleanup_stale_files(&dir);
		metrics::gauge!("aidash_worker_spool_limit_bytes").set(ceiling_bytes as f64);
		metrics::gauge!("aidash_worker_spool_used_bytes").set(0.0);
		Ok(Arc::new(Self {
			dir: Some(dir),
			ceiling_bytes,
			state: Mutex::new(BudgetState::default()),
			notify: Notify::new(),
		}))
	}

	/// Load `AIDASH_WORKER_SPOOL_DIR` and `AIDASH_WORKER_SPOOL_MAX_BYTES`.
	///
	/// When `AIDASH_WORKER_SPOOL_DIR` is unset (e.g., local non-Helm runs),
	/// returns a disabled spool rather than silently writing to memory-backed `/tmp`.
	pub fn from_env() -> Result<Arc<Self>> {
		let dir = std::env::var_os("AIDASH_WORKER_SPOOL_DIR")
			.filter(|v| !v.is_empty())
			.map(PathBuf::from);
		let Some(dir) = dir else {
			return Ok(Self::disabled());
		};
		let max_bytes = std::env::var("AIDASH_WORKER_SPOOL_MAX_BYTES")
			.map_err(|_| {
				Error::Invalid(
					"AIDASH_WORKER_SPOOL_MAX_BYTES must be set when AIDASH_WORKER_SPOOL_DIR is set"
						.into(),
				)
			})?
			.trim()
			.parse::<u64>()
			.map_err(|_| {
				Error::Invalid(
					"AIDASH_WORKER_SPOOL_MAX_BYTES must be a positive decimal integer".into(),
				)
			})?;
		Self::new(dir, max_bytes)
	}

	pub fn directory(&self) -> Option<&Path> {
		self.dir.as_deref()
	}

	pub fn ceiling_bytes(&self) -> u64 {
		self.ceiling_bytes
	}

	pub fn snapshot(&self) -> BudgetSnapshot {
		self.lock().snapshot(self.ceiling_bytes)
	}

	/// Non-blocking spool file reservation. Safe for request capture
	/// (never fails ordinary inference) and while holding DB/authority locks.
	pub fn try_create(
		self: &Arc<Self>,
		workspace: &str,
		reserved_bytes: u64,
		purpose: &'static str,
	) -> std::result::Result<SpoolFile, BudgetRefusal> {
		let Some(dir) = &self.dir else {
			return Err(BudgetRefusal::SpoolDisabled {
				resource: "worker_spool",
			});
		};
		if reserved_bytes > self.ceiling_bytes {
			metrics::counter!("aidash_worker_spool_refusals_total", "reason" => "exceeds_ceiling")
				.increment(1);
			return Err(BudgetRefusal::ExceedsCeiling {
				resource: "worker_spool",
				requested: reserved_bytes,
				ceiling: self.ceiling_bytes,
			});
		}
		let mut state = self.lock();
		if !state.try_grant(self.ceiling_bytes, workspace, reserved_bytes) {
			let used = state.used_bytes;
			drop(state);
			metrics::counter!("aidash_worker_spool_refusals_total", "reason" => purpose)
				.increment(1);
			return Err(if is_holding_lock() {
				BudgetRefusal::NeedsReleaseAndReadmit {
					resource: "worker_spool",
					requested: reserved_bytes,
					used,
					ceiling: self.ceiling_bytes,
					reason: purpose,
				}
			} else {
				BudgetRefusal::Exhausted {
					resource: "worker_spool",
					requested: reserved_bytes,
					used,
					ceiling: self.ceiling_bytes,
					reason: purpose,
				}
			});
		}
		let used = state.used_bytes;
		drop(state);
		metrics::gauge!("aidash_worker_spool_used_bytes").set(used as f64);
		Ok(self.granted_file(dir, workspace, reserved_bytes, purpose))
	}

	/// A spool file for bytes this budget has already granted to `workspace`.
	fn granted_file(
		self: &Arc<Self>,
		dir: &Path,
		workspace: &str,
		reserved_bytes: u64,
		purpose: &'static str,
	) -> SpoolFile {
		let path = dir.join(format!("{SPOOL_FILE_PREFIX}{purpose}-{}", Uuid::new_v4()));
		SpoolFile {
			spool: self.clone(),
			path,
			workspace: workspace.to_owned(),
			reserved_bytes,
			written_bytes: 0,
			cleaned: Arc::new(AtomicBool::new(false)),
		}
	}

	/// Reserve the spool bytes one request needs before any of its files is
	/// opened (#1957 H8). The whole amount is granted at once or not at all, so
	/// a request never holds part of the spool while it waits for the rest:
	/// one over the ceiling fails at once, and requests that each fit alone
	/// take turns instead of deadlocking on partial reservations.
	pub async fn reserve(
		self: &Arc<Self>,
		workspace: &str,
		bytes: u64,
		purpose: &'static str,
	) -> std::result::Result<SpoolReservation, BudgetRefusal> {
		let Some(dir) = self.dir.clone() else {
			return Err(BudgetRefusal::SpoolDisabled {
				resource: "worker_spool",
			});
		};
		if bytes == 0 {
			return Ok(SpoolReservation {
				spool: self.clone(),
				dir,
				workspace: workspace.to_owned(),
				remaining: 0,
			});
		}
		// Take the grant through the fair waiting path, then hand its bytes to
		// the reservation: marking the never-created placeholder cleaned makes
		// its drop release nothing.
		let placeholder = self.create(workspace, bytes, purpose).await?;
		placeholder.cleaned.store(true, Ordering::Release);
		drop(placeholder);
		Ok(SpoolReservation {
			spool: self.clone(),
			dir,
			workspace: workspace.to_owned(),
			remaining: bytes,
		})
	}

	/// Reserve a spool file, waiting fairly if space is busy (fails fast if
	/// disabled, oversized, or called while holding DB/authority locks).
	pub async fn create(
		self: &Arc<Self>,
		workspace: &str,
		reserved_bytes: u64,
		purpose: &'static str,
	) -> std::result::Result<SpoolFile, BudgetRefusal> {
		let Some(_) = &self.dir else {
			return Err(BudgetRefusal::SpoolDisabled {
				resource: "worker_spool",
			});
		};
		if reserved_bytes > self.ceiling_bytes {
			metrics::counter!("aidash_worker_spool_refusals_total", "reason" => "exceeds_ceiling")
				.increment(1);
			return Err(BudgetRefusal::ExceedsCeiling {
				resource: "worker_spool",
				requested: reserved_bytes,
				ceiling: self.ceiling_bytes,
			});
		}
		if is_holding_lock() {
			return self.try_create(workspace, reserved_bytes, purpose);
		}
		let started = Instant::now();
		loop {
			let notified = self.notify.notified();
			tokio::pin!(notified);
			// Register before `try_create` so a concurrent `release()` cannot
			// fire `notify_waiters()` between state check and `.await`.
			notified.as_mut().enable();
			match self.try_create(workspace, reserved_bytes, purpose) {
				Ok(file) => {
					metrics::histogram!("aidash_worker_spool_wait_seconds", "reason" => purpose)
						.record(started.elapsed().as_secs_f64());
					return Ok(file);
				}
				Err(BudgetRefusal::Exhausted { .. }) => {
					notified.await;
				}
				Err(other) => return Err(other),
			}
		}
	}

	fn release(&self, workspace: &str, bytes: u64) {
		let mut state = self.lock();
		state.release(workspace, bytes);
		let used = state.used_bytes;
		drop(state);
		metrics::gauge!("aidash_worker_spool_used_bytes").set(used as f64);
		self.notify.notify_waiters();
	}

	fn lock(&self) -> MutexGuard<'_, BudgetState> {
		self.state.lock().unwrap_or_else(PoisonError::into_inner)
	}
}

/// Remove stale files left in the worker spool directory after a crash.
fn cleanup_stale_files(dir: &Path) {
	let Ok(entries) = fs::read_dir(dir) else {
		return;
	};
	for entry in entries.flatten() {
		let name = entry.file_name();
		if name.to_string_lossy().starts_with(SPOOL_FILE_PREFIX) {
			let _ = fs::remove_file(entry.path());
		}
	}
}

/// Detect disk-full (`ENOSPC`) across platforms.
pub fn is_enospc(error: &io::Error) -> bool {
	error.kind() == io::ErrorKind::StorageFull || error.raw_os_error() == Some(28)
}

/// Spool bytes reserved for one request by [`WorkerSpool::reserve`]. Files
/// take their bytes from it; whatever is left returns to the spool on drop.
#[derive(Debug)]
pub struct SpoolReservation {
	spool: Arc<WorkerSpool>,
	dir: PathBuf,
	workspace: String,
	remaining: u64,
}

impl SpoolReservation {
	/// A spool file for `bytes` of this reservation. Never waits.
	pub fn file(
		&mut self,
		bytes: u64,
		purpose: &'static str,
	) -> std::result::Result<SpoolFile, BudgetRefusal> {
		if bytes > self.remaining {
			return Err(BudgetRefusal::ExceedsCeiling {
				resource: "worker_spool_reservation",
				requested: bytes,
				ceiling: self.remaining,
			});
		}
		self.remaining -= bytes;
		Ok(self
			.spool
			.granted_file(&self.dir, &self.workspace, bytes, purpose))
	}
}

impl Drop for SpoolReservation {
	fn drop(&mut self) {
		if self.remaining > 0 {
			self.spool.release(&self.workspace, self.remaining);
		}
	}
}

/// RAII handle owning one temporary file and its pre-reserved byte quota inside [`WorkerSpool`].
/// Always unlinks the file and releases capacity on drop, abort, cancellation, or panic.
#[derive(Debug)]
pub struct SpoolFile {
	spool: Arc<WorkerSpool>,
	path: PathBuf,
	workspace: String,
	reserved_bytes: u64,
	written_bytes: u64,
	cleaned: Arc<AtomicBool>,
}

impl SpoolFile {
	pub fn path(&self) -> &Path {
		&self.path
	}

	pub fn reserved_bytes(&self) -> u64 {
		self.reserved_bytes
	}

	pub fn written_bytes(&self) -> u64 {
		self.written_bytes
	}

	pub fn set_written_bytes(&mut self, bytes: u64) {
		self.written_bytes = bytes;
	}

	/// Non-blocking growth of this file's reservation for streaming writes whose
	/// final length is unknown up front. Refuses immediately when the spool is
	/// full or `reserved_bytes + additional` exceeds the ceiling, so concurrent
	/// writers can never deadlock each other waiting to grow.
	pub fn try_reserve_more(&mut self, additional: u64) -> std::result::Result<(), BudgetRefusal> {
		if additional == 0 {
			return Ok(());
		}
		let Some(next) = self.reserved_bytes.checked_add(additional) else {
			metrics::counter!("aidash_worker_spool_refusals_total", "reason" => "exceeds_ceiling")
				.increment(1);
			return Err(BudgetRefusal::ExceedsCeiling {
				resource: "worker_spool",
				requested: u64::MAX,
				ceiling: self.spool.ceiling_bytes,
			});
		};
		if next > self.spool.ceiling_bytes {
			metrics::counter!("aidash_worker_spool_refusals_total", "reason" => "exceeds_ceiling")
				.increment(1);
			return Err(BudgetRefusal::ExceedsCeiling {
				resource: "worker_spool",
				requested: next,
				ceiling: self.spool.ceiling_bytes,
			});
		}
		let mut state = self.spool.lock();
		if !state.try_grant(self.spool.ceiling_bytes, &self.workspace, additional) {
			let used = state.used_bytes;
			drop(state);
			metrics::counter!("aidash_worker_spool_refusals_total", "reason" => "spool_grow")
				.increment(1);
			return Err(if is_holding_lock() {
				BudgetRefusal::NeedsReleaseAndReadmit {
					resource: "worker_spool",
					requested: additional,
					used,
					ceiling: self.spool.ceiling_bytes,
					reason: "spool_grow",
				}
			} else {
				BudgetRefusal::Exhausted {
					resource: "worker_spool",
					requested: additional,
					used,
					ceiling: self.spool.ceiling_bytes,
					reason: "spool_grow",
				}
			});
		}
		let used = state.used_bytes;
		drop(state);
		self.reserved_bytes = next;
		metrics::gauge!("aidash_worker_spool_used_bytes").set(used as f64);
		Ok(())
	}

	/// Map an I/O error, recording `ENOSPC` metrics and returning an ADR 0146 refusal.
	pub fn map_io_error(&self, error: io::Error) -> Error {
		if is_enospc(&error) {
			metrics::counter!("aidash_worker_spool_enospc_total").increment(1);
			BudgetRefusal::NoSpace {
				resource: "worker_spool",
				requested: self.reserved_bytes,
			}
			.into()
		} else {
			Error::Unavailable(format!("worker spool I/O failed: {error}"))
		}
	}

	/// Read all spooled bytes (bounded by `max_bytes`) and unlink immediately afterward.
	pub fn read_to_string_and_remove(self, max_bytes: u64) -> Result<String> {
		use std::io::Read as _;
		let file = fs::File::open(&self.path).map_err(|e| self.map_io_error(e))?;
		let mut buf = String::new();
		file.take(max_bytes.saturating_add(1))
			.read_to_string(&mut buf)
			.map_err(|e| self.map_io_error(e))?;
		if buf.len() as u64 > max_bytes {
			return Err(Error::Invalid(format!(
				"worker spool entry exceeded {max_bytes} bytes"
			)));
		}
		Ok(buf)
	}
}

impl Drop for SpoolFile {
	fn drop(&mut self) {
		if !self.cleaned.swap(true, Ordering::AcqRel) {
			let _ = fs::remove_file(&self.path);
			self.spool.release(&self.workspace, self.reserved_bytes);
		}
	}
}

/// Disk-backed request capture written incrementally during HTTP send
/// (zero RAM retention of the up-to-16 MiB wire body; deleted on completion,
/// abort, expiry, or drop).
///
/// Rust drops struct fields in declaration order: `writer` is declared before
/// `spool_file` so the buffered file descriptor closes before `SpoolFile::drop`
/// unlinks the path and releases reserved capacity.
pub struct SpoolCapture {
	writer: Option<io::BufWriter<fs::File>>,
	spool_file: SpoolFile,
	written: u64,
}

impl SpoolCapture {
	pub fn open(
		spool: &Arc<WorkerSpool>,
		workspace: &str,
		expected_bytes: u64,
	) -> std::result::Result<Self, BudgetRefusal> {
		let spool_file = spool.try_create(workspace, expected_bytes, "request_capture")?;
		let file = fs::OpenOptions::new()
			.write(true)
			.create_new(true)
			.open(spool_file.path())
			.map_err(|error| {
				if is_enospc(&error) {
					metrics::counter!("aidash_worker_spool_enospc_total").increment(1);
					BudgetRefusal::NoSpace {
						resource: "worker_spool",
						requested: expected_bytes,
					}
				} else {
					BudgetRefusal::Exhausted {
						resource: "worker_spool",
						requested: expected_bytes,
						used: 0,
						ceiling: spool.ceiling_bytes(),
						reason: "request_capture_open_failed",
					}
				}
			})?;
		Ok(Self {
			spool_file,
			writer: Some(io::BufWriter::with_capacity(64 * 1024, file)),
			written: 0,
		})
	}

	pub fn write_chunk(&mut self, bytes: &[u8]) -> Result<()> {
		let next = self
			.written
			.checked_add(bytes.len() as u64)
			.ok_or_else(|| Error::Invalid("request capture byte count overflow".into()))?;
		if next > self.spool_file.reserved_bytes() {
			return Err(Error::Invalid(
				"request capture exceeded reserved spool capacity".into(),
			));
		}
		let writer = self
			.writer
			.as_mut()
			.ok_or_else(|| Error::Invalid("request capture already closed".into()))?;
		writer
			.write_all(bytes)
			.map_err(|e| self.spool_file.map_io_error(e))?;
		self.written = next;
		Ok(())
	}

	pub fn finish(mut self) -> Result<SpoolFile> {
		if let Some(mut writer) = self.writer.take() {
			writer
				.flush()
				.map_err(|e| self.spool_file.map_io_error(e))?;
		}
		self.spool_file.set_written_bytes(self.written);
		Ok(self.spool_file)
	}
}

/// Handle to a completed disk-backed request capture awaiting
/// accepted-attempt persistence (15-minute expiry; auto-deleted on drop).
pub struct CapturedSpoolRequest {
	pub provider: String,
	pub wire: aidash_domain::model::WireApi,
	pub session: Option<String>,
	pub captured_at: Instant,
	pub file: SpoolFile,
}

impl CapturedSpoolRequest {
	/// Cross-worker request prefix lifetime (ADR 0126 / ADR 0246).
	pub const TTL: std::time::Duration = std::time::Duration::from_secs(15 * 60);

	pub fn is_expired(&self, now: Instant) -> bool {
		now.saturating_duration_since(self.captured_at) >= Self::TTL
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	struct TestDir(PathBuf);

	impl TestDir {
		fn new() -> Self {
			let path = std::env::temp_dir().join(format!("aidash-spool-test-{}", Uuid::new_v4()));
			fs::create_dir_all(&path).unwrap();
			Self(path)
		}

		fn path(&self) -> &Path {
			&self.0
		}
	}

	impl Drop for TestDir {
		fn drop(&mut self) {
			let _ = fs::remove_dir_all(&self.0);
		}
	}

	#[tokio::test]
	async fn a_request_reserves_its_whole_spool_or_nothing() {
		let dir = TestDir::new();
		let spool = WorkerSpool::new(dir.path().to_path_buf(), 100).unwrap();
		// Two 60-byte files of one request exceed the spool together: refused
		// at once, holding nothing.
		assert!(matches!(
			spool.reserve("workspace-a", 120, "batch").await,
			Err(BudgetRefusal::ExceedsCeiling { .. })
		));
		assert_eq!(spool.snapshot().used_bytes, 0);
		// Two requests that each fit alone take turns.
		let mut first = spool.reserve("workspace-a", 60, "batch").await.unwrap();
		let file = first.file(60, "blob_verify").unwrap();
		assert!(first.file(1, "blob_verify").is_err());
		let second = {
			let spool = spool.clone();
			tokio::spawn(async move { spool.reserve("workspace-b", 60, "batch").await })
		};
		tokio::task::yield_now().await;
		assert!(!second.is_finished());
		assert_eq!(spool.snapshot().used_bytes, 60);
		drop(file);
		drop(first);
		let second = tokio::time::timeout(std::time::Duration::from_secs(5), second)
			.await
			.unwrap()
			.unwrap()
			.unwrap();
		assert_eq!(spool.snapshot().used_bytes, 60);
		drop(second);
		assert_eq!(spool.snapshot().used_bytes, 0);
	}

	#[tokio::test]
	async fn reassigning_a_permit_keeps_global_usage_and_releases_once() {
		let budget = WorkingMemoryBudget::new(1024);
		let mut permit = budget.try_acquire("__worker_slot__", 1024, "step").unwrap();
		permit.assign_workspace("workspace-a".into());
		let snapshot = budget.snapshot();
		assert_eq!(snapshot.used_bytes, 1024);
		assert_eq!(snapshot.per_workspace_used.get("workspace-a"), Some(&1024));
		assert!(!snapshot.per_workspace_used.contains_key("__worker_slot__"));
		assert!(matches!(
			budget.try_acquire("workspace-b", 1, "step"),
			Err(BudgetRefusal::Exhausted { .. })
		));
		drop(permit);
		let snapshot = budget.snapshot();
		assert_eq!(snapshot.used_bytes, 0);
		assert!(snapshot.per_workspace_used.is_empty());
	}

	#[tokio::test]
	async fn oversized_single_operation_fails_fast() {
		let budget = WorkingMemoryBudget::new(1024);
		let err = budget
			.acquire("workspace-a", 2048, "step")
			.await
			.unwrap_err();
		assert!(matches!(
			err,
			BudgetRefusal::ExceedsCeiling {
				requested: 2048,
				ceiling: 1024,
				..
			}
		));
	}

	#[tokio::test]
	async fn holding_lock_never_waits_and_requests_release_and_readmit() {
		let budget = WorkingMemoryBudget::new(1024);
		let _held = budget.acquire("workspace-a", 1024, "step").await.unwrap();
		let err = with_held_lock(budget.acquire("workspace-a", 128, "escalate"))
			.await
			.unwrap_err();
		assert!(matches!(
			err,
			BudgetRefusal::NeedsReleaseAndReadmit {
				requested: 128,
				used: 1024,
				ceiling: 1024,
				reason: "escalate",
				..
			}
		));
		drop(_held);
		let grown = budget
			.acquire("workspace-a", 128, "escalate")
			.await
			.unwrap();
		assert_eq!(grown.total_bytes(), 128);
	}

	#[tokio::test]
	async fn sub_allocation_prevents_double_permitting_and_releases_on_drop() {
		let budget = WorkingMemoryBudget::new(1024);
		let permit = budget.acquire("workspace-a", 512, "step").await.unwrap();
		let child = permit.try_sub_allocate(256).expect("covered by step");
		assert!(permit.try_sub_allocate(300).is_none());
		assert_eq!(budget.snapshot().used_bytes, 512);
		drop(child);
		assert!(permit.try_sub_allocate(512).is_some());
		drop(permit);
		assert_eq!(budget.snapshot().used_bytes, 0);
	}

	#[tokio::test]
	async fn cancelled_waiter_does_not_leak_permits_or_block_others() {
		let budget = WorkingMemoryBudget::new(100);
		let first = budget.acquire("t1", 100, "step").await.unwrap();
		let waiter = tokio::spawn({
			let budget = budget.clone();
			async move { budget.acquire("t2", 100, "step").await }
		});
		tokio::time::sleep(std::time::Duration::from_millis(20)).await;
		assert_eq!(budget.snapshot().waiting_count, 1);
		waiter.abort();
		let _ = waiter.await;
		assert_eq!(budget.snapshot().waiting_count, 0);
		drop(first);
		let next = tokio::time::timeout(
			std::time::Duration::from_secs(1),
			budget.acquire("t3", 100, "step"),
		)
		.await
		.unwrap()
		.unwrap();
		assert_eq!(next.total_bytes(), 100);
		drop(next);
		assert_eq!(budget.snapshot().used_bytes, 0);
	}

	#[test]
	fn spool_cleans_stale_files_reserves_capacity_and_unlinks_on_drop() {
		let dir = TestDir::new();
		let stale = dir.path().join(format!("{SPOOL_FILE_PREFIX}stale-old"));
		fs::write(&stale, b"orphan").unwrap();
		let spool = WorkerSpool::new(dir.path().to_path_buf(), 1024).unwrap();
		assert!(!stale.exists());

		let mut capture = SpoolCapture::open(&spool, "workspace-a", 16).unwrap();
		let path = capture.spool_file.path().to_path_buf();
		capture.write_chunk(b"hello ").unwrap();
		capture.write_chunk(b"world!").unwrap();
		let file = capture.finish().unwrap();
		assert!(path.exists());
		assert_eq!(spool.snapshot().used_bytes, 16);
		let content = file.read_to_string_and_remove(16).unwrap();
		assert_eq!(content, "hello world!");
		assert!(!path.exists());
		assert_eq!(spool.snapshot().used_bytes, 0);
	}

	#[test]
	fn spool_try_reserve_more_grows_non_blockingly_and_releases_all_bytes_on_drop() {
		let dir = TestDir::new();
		let spool = WorkerSpool::new(dir.path().to_path_buf(), 100).unwrap();
		let mut growing = spool.try_create("workspace-a", 10, "web_download").unwrap();
		let other = spool.try_create("workspace-b", 60, "other").unwrap();

		growing.try_reserve_more(0).unwrap();
		growing.try_reserve_more(25).unwrap();
		assert_eq!(growing.reserved_bytes(), 35);
		assert_eq!(spool.snapshot().used_bytes, 95);

		// Not enough headroom for another 10 bytes: fails immediately without blocking.
		assert!(matches!(
			growing.try_reserve_more(10),
			Err(BudgetRefusal::Exhausted { requested: 10, .. })
		));
		assert_eq!(growing.reserved_bytes(), 35);

		// Past the process ceiling: fails immediately with ExceedsCeiling.
		assert!(matches!(
			growing.try_reserve_more(70),
			Err(BudgetRefusal::ExceedsCeiling {
				requested: 105,
				ceiling: 100,
				..
			})
		));

		drop(other);
		growing.try_reserve_more(65).unwrap();
		assert_eq!(growing.reserved_bytes(), 100);
		assert_eq!(spool.snapshot().used_bytes, 100);

		drop(growing);
		assert_eq!(spool.snapshot().used_bytes, 0);
	}

	#[test]
	fn spool_exhaustion_and_ttl_expiry_behave_as_specified() {
		let dir = TestDir::new();
		let spool = WorkerSpool::new(dir.path().to_path_buf(), 10).unwrap();
		let _held = SpoolCapture::open(&spool, "t1", 8).unwrap();
		let err = SpoolCapture::open(&spool, "t2", 4).err().unwrap();
		assert!(matches!(err, BudgetRefusal::Exhausted { .. }));

		let file = spool.try_create("t3", 2, "request_capture").unwrap();
		fs::write(file.path(), b"ok").unwrap();
		let captured = CapturedSpoolRequest {
			provider: "openrouter".into(),
			wire: aidash_domain::model::WireApi::Chat,
			session: None,
			captured_at: Instant::now() - CapturedSpoolRequest::TTL,
			file,
		};
		assert!(captured.is_expired(Instant::now()));
		let path = captured.file.path().to_owned();
		drop(captured);
		assert!(!path.exists());
	}

	#[test]
	fn growing_a_claimed_permit_only_charges_the_delta_to_its_workspace() {
		let budget = WorkingMemoryBudget::new(100);
		let mut permit = budget.try_acquire("slot", 25, "step").unwrap();
		permit.assign_workspace("alpha".into());
		permit.assign_workspace("alpha".into());
		assert_eq!(permit.workspace(), "alpha");
		let other = budget.try_acquire("beta", 30, "step").unwrap();
		budget.try_grow(&mut permit, 70, "capture").unwrap();
		budget.try_grow(&mut permit, 50, "capture").unwrap();

		assert!(matches!(
			budget.try_grow(&mut permit, 71, "capture"),
			Err(BudgetRefusal::Exhausted {
				requested: 1,
				used: 100,
				..
			})
		));
		assert!(matches!(
			budget.try_grow(&mut permit, 101, "capture"),
			Err(BudgetRefusal::ExceedsCeiling {
				requested: 101,
				ceiling: 100,
				..
			})
		));
		assert_eq!(permit.total_bytes(), 70);
		assert_eq!(
			budget.snapshot().per_workspace_used,
			BTreeMap::from([("alpha".into(), 70), ("beta".into(), 30)])
		);
		drop(permit);
		assert_eq!(budget.snapshot().used_bytes, 30);
		drop(other);
		assert!(matches!(
			budget.try_acquire_probe("alpha", 101, "step"),
			Err(BudgetRefusal::ExceedsCeiling { requested: 101, .. })
		));
		assert!(budget.snapshot().per_workspace_used.is_empty());
	}

	#[tokio::test]
	async fn locked_spool_requests_distinguish_disabled_oversized_and_busy_storage() {
		let disabled = WorkerSpool::disabled();
		assert!(matches!(
			disabled.reserve("a", 1, "blob").await,
			Err(BudgetRefusal::SpoolDisabled { .. })
		));
		assert!(matches!(
			disabled.create("a", 1, "blob").await,
			Err(BudgetRefusal::SpoolDisabled { .. })
		));
		assert!(matches!(
			SpoolCapture::open(&disabled, "a", 1),
			Err(BudgetRefusal::SpoolDisabled { .. })
		));

		let dir = TestDir::new();
		let spool = WorkerSpool::new(dir.path().to_owned(), 10).unwrap();
		assert!(matches!(
			spool.try_create("a", 11, "blob"),
			Err(BudgetRefusal::ExceedsCeiling { requested: 11, .. })
		));
		let mut empty = spool.reserve("a", 0, "blob").await.unwrap();
		assert!(empty.file(1, "blob").is_err());
		assert_eq!(spool.snapshot().used_bytes, 0);
		let mut file = spool.try_create("b", 10, "download").unwrap();
		let busy = with_held_lock(spool.create("a", 5, "blob")).await;
		assert!(matches!(
			busy,
			Err(BudgetRefusal::NeedsReleaseAndReadmit {
				requested: 5,
				used: 10,
				reason: "blob",
				..
			})
		));
		assert!(matches!(
			file.try_reserve_more(u64::MAX),
			Err(BudgetRefusal::ExceedsCeiling {
				requested: u64::MAX,
				..
			})
		));
		assert_eq!(file.reserved_bytes(), 10);
		drop(file);
		let file = with_held_lock(spool.create("a", 5, "blob")).await.unwrap();
		let mut other = spool.try_create("b", 5, "download").unwrap();
		let growth = with_held_lock(async { other.try_reserve_more(1) }).await;
		assert!(matches!(
			growth,
			Err(BudgetRefusal::NeedsReleaseAndReadmit {
				requested: 1,
				reason: "spool_grow",
				..
			})
		));
		drop(file);
		other.try_reserve_more(5).unwrap();
		assert_eq!(other.reserved_bytes(), 10);
		drop(other);
		assert_eq!(spool.snapshot().used_bytes, 0);
	}

	#[test]
	fn capture_errors_never_leave_partial_files_or_reservations() {
		let dir = TestDir::new();
		let spool = WorkerSpool::new(dir.path().to_owned(), 4).unwrap();
		let mut capture = SpoolCapture::open(&spool, "a", 4).unwrap();
		capture.write_chunk(b"abc").unwrap();
		assert!(matches!(capture.write_chunk(b"de"), Err(Error::Invalid(_))));
		let file = capture.finish().unwrap();
		assert_eq!(file.written_bytes(), 3);
		let path = file.path().to_owned();
		assert_eq!(fs::read(&path).unwrap(), b"abc");
		assert!(
			matches!(file.map_io_error(io::Error::from(io::ErrorKind::StorageFull)),
		    Error::Unavailable(message) if message.contains("ENOSPC") && message.contains("4 bytes"))
		);
		assert!(matches!(
			file.read_to_string_and_remove(2),
			Err(Error::Invalid(_))
		));
		assert!(!path.exists());
		assert_eq!(spool.snapshot().used_bytes, 0);

		let mut capture = SpoolCapture::open(&spool, "a", 4).unwrap();
		capture.write_chunk(&[0xff]).unwrap();
		let invalid = capture.finish().unwrap();
		assert!(matches!(
			invalid.read_to_string_and_remove(4),
			Err(Error::Unavailable(_))
		));
		assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
		fs::remove_dir(dir.path()).unwrap();
		assert!(matches!(
			SpoolCapture::open(&spool, "a", 4),
			Err(BudgetRefusal::Exhausted {
				reason: "request_capture_open_failed",
				..
			})
		));
		assert_eq!(spool.snapshot().used_bytes, 0);
	}

	#[test]
	fn worker_settings_enforce_positive_limits_and_explicit_spool_storage() {
		const CASE: &str = "AIDASH_TEST_WORKER_SETTINGS";
		const MEMORY: &str = "AIDASH_WORKER_MEMORY_BUDGET_BYTES";
		const DIRECTORY: &str = "AIDASH_WORKER_SPOOL_DIR";
		const SPOOL: &str = "AIDASH_WORKER_SPOOL_MAX_BYTES";

		// Use a fresh process per configuration so parallel tests keep their own environment.
		let Ok(case) = std::env::var(CASE) else {
			let dir = TestDir::new();
			for value in ["unset", "missing", "zero", "malformed", "valid"] {
				let mut command = std::process::Command::new(std::env::current_exe().unwrap());
				let name = std::thread::current().name().unwrap().to_owned();
				command
					.args(["--exact", &name])
					.env(CASE, value)
					.env_remove(MEMORY)
					.env_remove(SPOOL)
					.env_remove(DIRECTORY);
				if value != "unset" {
					command.env(DIRECTORY, dir.path());
				}
				if let Some(limit) = match value {
					"zero" => Some("0"),
					"malformed" => Some("1kb"),
					"valid" => Some(" 1024 "),
					_ => None,
				} {
					command.env(MEMORY, limit).env(SPOOL, limit);
				}
				let result = command.output().unwrap();
				let log = String::from_utf8_lossy(&result.stdout);
				assert!(
					result.status.success() && log.contains("1 passed"),
					"{value}: {log}"
				);
			}
			return;
		};
		let memory = WorkingMemoryBudget::from_env();
		let spool = WorkerSpool::from_env();
		match case.as_str() {
			"unset" => {
				assert!(memory.unwrap().ceiling_bytes() >= MIN_WORKING_MEMORY_BYTES);
				assert_eq!(spool.unwrap().directory(), None);
			}
			"missing" => assert!(matches!(spool,Err(Error::Invalid(s)) if s.contains(SPOOL))),
			"valid" => {
				assert_eq!(memory.unwrap().step_capacity(256), 4);
				let spool = spool.unwrap();
				assert_eq!(spool.ceiling_bytes(), 1024);
				assert_eq!(
					spool.directory().unwrap(),
					Path::new(&std::env::var_os(DIRECTORY).unwrap())
				);
			}
			_ => {
				assert!(matches!(memory,Err(Error::Invalid(s)) if s.contains(MEMORY)));
				assert!(matches!(spool,Err(Error::Invalid(s)) if s.contains(SPOOL)));
			}
		}
	}

	#[tokio::test]
	async fn workspace_fair_wakeup_prevents_starvation() {
		let budget = WorkingMemoryBudget::new(100);
		let p1 = budget.acquire("heavy", 50, "step").await.unwrap();
		let p2 = budget.acquire("heavy", 50, "step").await.unwrap();
		let order = Arc::new(Mutex::new(Vec::new()));
		let t_heavy = tokio::spawn({
			let budget = budget.clone();
			let order = order.clone();
			async move {
				let _p = budget.acquire("heavy", 50, "step").await.unwrap();
				order.lock().unwrap().push("heavy");
			}
		});
		tokio::time::sleep(std::time::Duration::from_millis(15)).await;
		let t_light = tokio::spawn({
			let budget = budget.clone();
			let order = order.clone();
			async move {
				let _p = budget.acquire("light", 50, "step").await.unwrap();
				order.lock().unwrap().push("light");
			}
		});
		tokio::time::sleep(std::time::Duration::from_millis(15)).await;
		drop(p1);
		t_light.await.unwrap();
		drop(p2);
		t_heavy.await.unwrap();
		assert_eq!(*order.lock().unwrap(), vec!["light", "heavy"]);
	}
}
