//! Step Admission (ADR 0153).
//!
//! A worker step holds several Work connections at once: the Run authority
//! lease, the step's own data connection, and one more for each tool call of a
//! Tool Batch beyond the first. If every slot claimed a Run and then asked for
//! those connections, slots holding some would wait for slots holding others,
//! and the wait would end in `Pool timed out`. So a slot waits here, before it
//! claims anything, until the Work pool can give its step every connection it
//! may hold. A step that cannot be admitted waits; it never starts and then
//! fails for lack of a connection.
//!
//! What is left of the Work pool after the steps' share serves everything else
//! that borrows from it briefly: requests, the outbox, claims, lease renewals
//! and interruption polls.
use std::{sync::Arc, time::Instant};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// The share of the Work pool kept for work other than steps, and its floor.
const HEADROOM_PERCENT: usize = 30;
const MINIMUM_HEADROOM: usize = 3;

#[derive(Debug)]
pub struct StepAdmission {
	permits: Arc<Semaphore>,
	/// Work connections one step may hold at once.
	weight: u32,
	/// Steps that can run at once.
	steps: usize,
}

impl StepAdmission {
	/// Admission for a Work pool of `work` connections and a process Tool
	/// Parallelism ceiling of `tool_parallelism`.
	pub fn new(work: usize, tool_parallelism: usize) -> Self {
		let weight = step_weight(tool_parallelism);
		let available = work.saturating_sub(headroom(work)).max(weight);
		let steps = available / weight;
		Self {
			permits: Arc::new(Semaphore::new(steps * weight)),
			weight: weight as u32,
			steps,
		}
	}

	/// How many steps can run at once.
	pub fn steps(&self) -> usize {
		self.steps
	}

	/// Work connections one step may hold at once.
	pub fn weight(&self) -> u32 {
		self.weight
	}

	/// Wait until a step can be admitted. The permit is held until the step and
	/// anything it claimed have finished.
	pub async fn admit(&self) -> OwnedSemaphorePermit {
		let started = Instant::now();
		let permit = self
			.permits
			.clone()
			.acquire_many_owned(self.weight)
			.await
			.expect("the step admission semaphore is never closed");
		metrics::histogram!("aidash_step_admission_wait_seconds")
			.record(started.elapsed().as_secs_f64());
		permit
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
}
