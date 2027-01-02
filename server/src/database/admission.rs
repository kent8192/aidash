//! Step Admission (ADR 0153, ADR 0246).
//!
//! A worker step holds several Work connections at once (the Run authority lease,
//! the step's data connection, and one extra per batched tool call beyond the
//! first) AND non-streaming working memory (context decoding, tool results,
//! streaming buffers, SSE assembly, auxiliary calls, and background jobs).
//!
//! To prevent hold-and-wait deadlocks:
//! - A slot waits here, holding NO DB connections or authority locks, until BOTH
//!   an initial working-memory permit ([`WorkingMemoryBudget`]) and the full Work
//!   pool connection weight are available.
//! - If one pool is free and the other is busy, the acquired permit is dropped
//!   before waiting on the busy pool (zero hold-and-wait).
//! - Once admitted, callers holding DB connections or authority locks MUST never
//!   block waiting for additional memory or spool permits; they use
//!   [`StepPermitGuard::try_escalate_memory`] and release-and-readmit instead.
use aidash_application::worker_budget::{
	BudgetRefusal, DEFAULT_WORKING_MEMORY_BYTES, MemoryPermit, STEP_INITIAL_MEMORY_BYTES,
	WorkerSpool, WorkingMemoryBudget,
};
use std::{sync::Arc, time::Instant};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use uuid::Uuid;

/// The share of the Work pool kept for work other than steps, and its floor.
const HEADROOM_PERCENT: usize = 30;
const MINIMUM_HEADROOM: usize = 3;

/// Held for the lifetime of an admitted step. Dropping it releases both the
/// Work pool connection weight and the working-memory permit atomically, even
/// on cancellation, timeout, panic, or lease loss.
#[derive(Debug)]
pub struct StepPermitGuard {
	_work: OwnedSemaphorePermit,
	memory: MemoryPermit,
}

impl StepPermitGuard {
	/// Assign the pre-claim working-memory permit to the claimed Run's
	/// Workspace for fair anti-starvation tracking.
	pub fn assign_workspace(&mut self, workspace: Uuid) {
		self.memory.assign_workspace(workspace.to_string());
	}

	/// Borrow bytes from this step's permit for an auxiliary call without
	/// double-permitting.
	pub fn try_sub_allocate_memory(
		&self,
		bytes: u64,
	) -> Option<aidash_application::worker_budget::MemorySubPermit> {
		self.memory.try_sub_allocate(bytes)
	}

	/// Non-blocking escalation safe while holding DB connections or authority locks.
	/// On `NeedsReleaseAndReadmit`, drop held resources and re-admit via [`StepAdmission`].
	pub fn try_escalate_memory(
		&mut self,
		admission: &StepAdmission,
		target_bytes: u64,
		reason: &'static str,
	) -> Result<(), BudgetRefusal> {
		admission
			.memory
			.try_grow(&mut self.memory, target_bytes, reason)
	}

	pub fn memory_bytes(&self) -> u64 {
		self.memory.total_bytes()
	}
}

/// Holds both the half-ceiling HTTP/ACP memory permit and the matching
/// reservation on the shared process-wide working-memory budget.
///
/// Permits are always acquired in fixed order (`http_memory`, then `memory`)
/// and dropped together (`_shared` first, then `_http`, LIFO relative to
/// acquisition) so Steps always retain the other half of the budget.
#[derive(Debug)]
pub struct HttpMemoryPermit {
	_shared: MemoryPermit,
	_http: MemoryPermit,
}

#[derive(Debug)]
pub(crate) enum HttpMemoryRefusal {
	Refused(BudgetRefusal),
	TimedOut,
}

/// Reserve up to `http_memory.ceiling_bytes()` (half of the shared budget) for
/// a large HTTP body or ACP bundle download under one timeout covering both
/// permits. Always acquires `http_memory` first and `shared_memory` second.
/// `owner` names whose share the bytes count against, usually a Workspace.
pub(crate) async fn acquire_http_memory(
	http_memory: &Arc<WorkingMemoryBudget>,
	shared_memory: &Arc<WorkingMemoryBudget>,
	owner: &str,
	requested_bytes: u64,
	wait: std::time::Duration,
	reason: &'static str,
) -> std::result::Result<HttpMemoryPermit, HttpMemoryRefusal> {
	let cost = requested_bytes
		.min(http_memory.ceiling_bytes())
		.min(shared_memory.ceiling_bytes());
	match tokio::time::timeout(wait, async {
		let http = http_memory.acquire(owner, cost, reason).await?;
		let shared = shared_memory.acquire(owner, cost, reason).await?;
		Ok::<_, BudgetRefusal>(HttpMemoryPermit {
			_shared: shared,
			_http: http,
		})
	})
	.await
	{
		Ok(Ok(permit)) => Ok(permit),
		Ok(Err(refusal)) => Err(HttpMemoryRefusal::Refused(refusal)),
		Err(_) => Err(HttpMemoryRefusal::TimedOut),
	}
}

#[derive(Debug)]
pub struct StepAdmission {
	permits: Arc<Semaphore>,
	memory: Arc<WorkingMemoryBudget>,
	http_memory: Arc<WorkingMemoryBudget>,
	spool: Arc<WorkerSpool>,
	/// Work connections one step may hold at once.
	weight: u32,
	/// Steps admitted by the Work pool alone.
	work_steps: usize,
	/// Initial working-memory reservation per admitted step.
	step_memory_bytes: u64,
	/// Steps that can run at once under BOTH the Work pool and working-memory budget.
	steps: usize,
}

impl StepAdmission {
	/// Admission for a Work pool of `work` connections and a process Tool
	/// Parallelism ceiling of `tool_parallelism`, using the default process-wide
	/// working-memory budget and a disabled spool.
	pub fn new(work: usize, tool_parallelism: usize) -> Self {
		Self::with_budgets(
			work,
			tool_parallelism,
			WorkingMemoryBudget::new(DEFAULT_WORKING_MEMORY_BYTES),
			WorkerSpool::disabled(),
		)
	}

	/// Admission sharing explicit process-wide working-memory and disk-spool budgets,
	/// creating the companion half-ceiling HTTP/ACP sub-budget.
	pub fn with_budgets(
		work: usize,
		tool_parallelism: usize,
		memory: Arc<WorkingMemoryBudget>,
		spool: Arc<WorkerSpool>,
	) -> Self {
		let http_memory = WorkingMemoryBudget::new_sub_budget((memory.ceiling_bytes() / 2).max(1));
		Self::with_all_budgets(work, tool_parallelism, memory, http_memory, spool)
	}

	/// Admission sharing explicit working-memory, half-ceiling HTTP/ACP, and
	/// disk-spool budgets.
	pub fn with_all_budgets(
		work: usize,
		tool_parallelism: usize,
		memory: Arc<WorkingMemoryBudget>,
		http_memory: Arc<WorkingMemoryBudget>,
		spool: Arc<WorkerSpool>,
	) -> Self {
		let weight = step_weight(tool_parallelism);
		let available = work.saturating_sub(headroom(work)).max(weight);
		let work_steps = available / weight;
		let step_memory_bytes = STEP_INITIAL_MEMORY_BYTES.min(memory.ceiling_bytes());
		let memory_steps = memory.step_capacity(step_memory_bytes).max(1);
		let steps = work_steps.min(memory_steps);
		Self {
			permits: Arc::new(Semaphore::new(work_steps * weight)),
			memory,
			http_memory,
			spool,
			weight: weight as u32,
			work_steps,
			step_memory_bytes,
			steps,
		}
	}

	/// How many steps can run at once under both the Work pool and memory budget.
	pub fn steps(&self) -> usize {
		self.steps
	}

	/// How many steps the Work pool alone admits (ADR 0153).
	pub fn work_steps(&self) -> usize {
		self.work_steps
	}

	/// Work connections one step may hold at once.
	pub fn weight(&self) -> u32 {
		self.weight
	}

	pub fn step_memory_bytes(&self) -> u64 {
		self.step_memory_bytes
	}

	pub fn memory(&self) -> &Arc<WorkingMemoryBudget> {
		&self.memory
	}

	pub fn http_memory(&self) -> &Arc<WorkingMemoryBudget> {
		&self.http_memory
	}

	pub fn spool(&self) -> &Arc<WorkerSpool> {
		&self.spool
	}

	/// Wait (holding NO DB connections or authority locks) until a step can be
	/// admitted under both the working-memory budget and the Work pool.
	pub async fn admit(&self) -> StepPermitGuard {
		self.admit_for("__worker_slot__", self.step_memory_bytes)
			.await
			.expect("default step memory reservation never exceeds process ceiling")
	}

	/// Admit a step for a known `owner`, usually a Workspace, and an explicit
	/// `memory_bytes` reservation (used on initial admission and
	/// release-and-readmit escalation).
	/// Fails fast if `memory_bytes` exceeds the process-wide working-memory ceiling.
	pub async fn admit_for(
		&self,
		owner: &str,
		memory_bytes: u64,
	) -> Result<StepPermitGuard, BudgetRefusal> {
		let started = Instant::now();
		if memory_bytes > self.memory.ceiling_bytes() {
			metrics::counter!("aidash_worker_memory_refusals_total", "reason" => "exceeds_ceiling")
				.increment(1);
			return Err(BudgetRefusal::ExceedsCeiling {
				resource: "worker_working_memory",
				requested: memory_bytes,
				ceiling: self.memory.ceiling_bytes(),
			});
		}
		if aidash_application::worker_budget::is_holding_lock() {
			return Err(BudgetRefusal::NeedsReleaseAndReadmit {
				resource: "worker_working_memory",
				requested: memory_bytes,
				used: self.memory.snapshot().used_bytes,
				ceiling: self.memory.ceiling_bytes(),
				reason: "step",
			});
		}
		let mut wait_reason = "none";
		loop {
			// Wait on the fair FIFO Work-pool semaphore while holding NO memory permit.
			// Never drop-and-re-try a FIFO semaphore permit when other waiters exist:
			// dropping passes the permit straight to the next waiter and starves
			// `try_acquire_many_owned` in a busy livelock ring.
			let work_started = Instant::now();
			let work_permit = self
				.permits
				.clone()
				.acquire_many_owned(self.weight)
				.await
				.expect("the step admission semaphore is never closed");
			if work_started.elapsed().as_millis() > 0 {
				wait_reason = "work_pool";
			}
			// Zero hold-and-wait: attempt non-blocking memory acquisition while
			// holding `work_permit`, and drop `work_permit` immediately if memory
			// is saturated.
			match self.memory.try_acquire_probe(owner, memory_bytes, "step") {
				Ok(memory_permit) => {
					metrics::histogram!(
						"aidash_step_admission_wait_seconds",
						"reason" => wait_reason
					)
					.record(started.elapsed().as_secs_f64());
					return Ok(StepPermitGuard {
						_work: work_permit,
						memory: memory_permit,
					});
				}
				Err(BudgetRefusal::Exhausted { .. }) => {
					drop(work_permit);
					wait_reason = "working_memory";
					let memory_permit = self.memory.acquire(owner, memory_bytes, "step").await?;
					match self.permits.clone().try_acquire_many_owned(self.weight) {
						Ok(work_permit) => {
							metrics::histogram!(
								"aidash_step_admission_wait_seconds",
								"reason" => wait_reason
							)
							.record(started.elapsed().as_secs_f64());
							return Ok(StepPermitGuard {
								_work: work_permit,
								memory: memory_permit,
							});
						}
						Err(_) => {
							drop(memory_permit);
							wait_reason = "work_pool";
							// Both pools are simultaneously contended; pause briefly
							// before re-entering the FIFO Work-pool queue so waiters
							// cannot spin-loop against each other.
							tokio::time::sleep(std::time::Duration::from_millis(2)).await;
						}
					}
				}
				Err(other) => {
					drop(work_permit);
					return Err(other);
				}
			}
		}
	}
}

/// The authority lease, the step's data connection, and one connection for
/// each batched tool call beyond the first.
pub fn step_weight(tool_parallelism: usize) -> usize {
	1 + tool_parallelism.max(1)
}

fn headroom(work: usize) -> usize {
	(work * HEADROOM_PERCENT)
		.div_ceil(100)
		.max(MINIMUM_HEADROOM)
}

#[cfg(test)]
mod tests {
	use super::*;
	use rstest::rstest;

	#[rstest]
	// The local budget of 66 leaves 47 Work connections: 15 kept, 32 for steps.
	#[case(47, 1, 16)]
	// The minimum budget of 12 leaves 8: 3 kept, 5 for steps of weight 2.
	#[case(8, 1, 2)]
	#[case(47, 4, 6)]
	// Too small a pool still admits one step at a time rather than none.
	#[case(3, 4, 1)]
	fn steps_fit_the_work_pool_beside_its_headroom(
		#[case] work: usize,
		#[case] tool_parallelism: usize,
		#[case] steps: usize,
	) {
		let admission = StepAdmission::new(work, tool_parallelism);
		assert_eq!(admission.steps(), steps);
		assert!(
			admission.steps() * admission.weight() as usize
				<= work.max(step_weight(tool_parallelism))
		);
	}

	#[tokio::test]
	async fn a_slot_waits_for_a_finished_step_instead_of_failing() {
		let admission = Arc::new(StepAdmission::new(8, 1));
		let first = admission.admit().await;
		let _second = admission.admit().await;
		let waiting = tokio::spawn({
			let admission = admission.clone();
			async move { admission.admit().await }
		});
		tokio::time::sleep(std::time::Duration::from_millis(50)).await;
		assert!(!waiting.is_finished());
		drop(first);
		let _third = tokio::time::timeout(std::time::Duration::from_secs(1), waiting)
			.await
			.expect("admitted once a step finished")
			.unwrap();
	}

	#[tokio::test]
	async fn step_admission_bounds_memory_and_never_deadlocks_on_release_and_readmit() {
		let memory = WorkingMemoryBudget::new(8 * 1024 * 1024);
		let spool = WorkerSpool::disabled();
		let admission = Arc::new(StepAdmission::with_budgets(47, 1, memory.clone(), spool));
		assert_eq!(admission.steps(), 2);

		let first = admission.admit_for("t1", 4 * 1024 * 1024).await.unwrap();
		let mut second = admission.admit_for("t2", 4 * 1024 * 1024).await.unwrap();

		// Escalating while holding a lock refuses immediately instead of deadlocking.
		let err = aidash_application::worker_budget::with_held_lock(async {
			second.try_escalate_memory(&admission, 8 * 1024 * 1024, "large_decode")
		})
		.await
		.unwrap_err();
		assert!(matches!(err, BudgetRefusal::NeedsReleaseAndReadmit { .. }));

		// Single request exceeding the process ceiling fails fast.
		let oversized = admission
			.admit_for("t2", 16 * 1024 * 1024)
			.await
			.unwrap_err();
		assert!(matches!(oversized, BudgetRefusal::ExceedsCeiling { .. }));

		// Release-and-readmit succeeds cleanly once capacity frees up.
		drop(second);
		drop(first);
		let escalated = admission.admit_for("t2", 8 * 1024 * 1024).await.unwrap();
		assert_eq!(escalated.memory_bytes(), 8 * 1024 * 1024);
		drop(escalated);
		assert_eq!(memory.snapshot().used_bytes, 0);
	}

	#[tokio::test]
	async fn many_concurrent_slots_make_progress_without_semaphore_probe_livelock() {
		let admission = Arc::new(StepAdmission::new(8, 1));
		assert_eq!(admission.work_steps(), 2);

		// Hold both Work-pool slots while 16 additional slots queue up (mimicking
		// worker_count=64 > work_steps in production).
		let first = admission.admit().await;
		let second = admission.admit().await;

		let mut tasks = Vec::new();
		for _ in 0..16 {
			let admission = admission.clone();
			tasks.push(tokio::spawn(async move {
				let permit = admission.admit().await;
				tokio::task::yield_now().await;
				drop(permit);
			}));
		}
		tokio::time::sleep(std::time::Duration::from_millis(50)).await;
		drop(first);
		drop(second);

		tokio::time::timeout(std::time::Duration::from_secs(2), async {
			for task in tasks {
				task.await.unwrap();
			}
		})
		.await
		.expect("all queued worker slots must be admitted without semaphore probe livelock");
		assert_eq!(admission.memory().snapshot().used_bytes, 0);
	}

	/// #1957 H8: force each fallback branch. A waiter whose memory probe fails
	/// waits for memory holding no Work; once memory frees while Work is taken,
	/// its second probe fails and it waits for Work holding no memory. Releasing
	/// both admits it, and a cancelled waiter leaks nothing.
	#[tokio::test]
	async fn the_combined_fallback_never_holds_one_resource_while_waiting_for_the_other() {
		const MIB: u64 = 1024 * 1024;
		let memory = WorkingMemoryBudget::new(8 * MIB);
		let admission = Arc::new(StepAdmission::with_budgets(
			8,
			1,
			memory.clone(),
			WorkerSpool::disabled(),
		));
		let all_work = admission.weight * admission.work_steps as u32;
		let idle = || std::time::Duration::from_millis(30);

		// Memory is held outside admission; Work is free.
		let memory_blocker = memory.try_acquire("other", 8 * MIB, "test").unwrap();
		let waiter = {
			let admission = admission.clone();
			tokio::spawn(async move { admission.admit_for("t1", 4 * MIB).await })
		};
		tokio::time::sleep(idle()).await;
		assert!(!waiter.is_finished());
		assert_eq!(
			admission.permits.available_permits(),
			all_work as usize,
			"a waiter for memory must not hold Work"
		);

		// Take all Work, then free memory: the waiter's next probe for Work fails.
		let work_blocker = admission
			.permits
			.clone()
			.acquire_many_owned(all_work)
			.await
			.unwrap();
		drop(memory_blocker);
		tokio::time::sleep(idle()).await;
		assert!(!waiter.is_finished());
		assert_eq!(
			memory.snapshot().used_bytes,
			0,
			"a waiter for Work must not hold memory"
		);

		// A second waiter is cancelled while blocked and leaks nothing.
		let cancelled = {
			let admission = admission.clone();
			tokio::spawn(async move { admission.admit_for("t2", 4 * MIB).await })
		};
		tokio::time::sleep(idle()).await;
		cancelled.abort();
		let _ = cancelled.await;

		drop(work_blocker);
		let admitted = tokio::time::timeout(std::time::Duration::from_secs(2), waiter)
			.await
			.expect("admitted once both resources are free")
			.unwrap()
			.unwrap();
		assert_eq!(admitted.memory_bytes(), 4 * MIB);
		drop(admitted);
		assert_eq!(memory.snapshot().used_bytes, 0);
		assert_eq!(admission.permits.available_permits(), all_work as usize);
	}

	#[tokio::test]
	async fn simultaneous_memory_and_work_pool_contention_makes_progress_without_deadlock() {
		let memory = WorkingMemoryBudget::new(8 * 1024 * 1024);
		let spool = WorkerSpool::disabled();
		let admission = Arc::new(StepAdmission::with_budgets(8, 1, memory.clone(), spool));
		assert_eq!(admission.work_steps(), 2);
		assert_eq!(admission.steps(), 2);

		let first = admission.admit_for("t1", 4 * 1024 * 1024).await.unwrap();
		let second = admission.admit_for("t2", 4 * 1024 * 1024).await.unwrap();

		let mut tasks = Vec::new();
		for i in 0..12 {
			let admission = admission.clone();
			let owner = format!("t{}", i % 3);
			tasks.push(tokio::spawn(async move {
				let permit = admission.admit_for(&owner, 4 * 1024 * 1024).await.unwrap();
				tokio::task::yield_now().await;
				drop(permit);
			}));
		}
		tokio::time::sleep(std::time::Duration::from_millis(50)).await;
		drop(first);
		drop(second);

		tokio::time::timeout(std::time::Duration::from_secs(3), async {
			for task in tasks {
				task.await.unwrap();
			}
		})
		.await
		.expect("all waiters must complete under simultaneous memory and work-pool contention");
		assert_eq!(memory.snapshot().used_bytes, 0);
	}
}
