//! Persisted with the business operation. A worker lease and a raw row
//! revision are deliberately absent from both identity and progress.
use crate::{TaskStatus, settlement::AttemptId};
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RetryOwner {
	Conductor,
	Requester,
	Operator,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Unit {
	FailureDelivery { attempt: AttemptId },
	JudgeReservation { attempt: AttemptId, round: u32 },
	PatchReconciliation { operation: Uuid },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Preconditions {
	pub attempt: AttemptId,
	pub home_terminal: Option<TaskStatus>,
	pub owner: Uuid,
	pub generation: u64,
	pub cancelled: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
	AlreadyApplied,
	StaleGeneration,
	PermanentRefusal,
	ExternalDependencyPending,
	TransientDatabaseFault,
	UnknownExternalEffect,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
	FinishReconciled,
	RetireObsolete,
	WaitForChange,
	Retry,
	Intervene(RetryOwner),
	Stopped,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Budget {
	pub unit: Unit,
	pub owner: RetryOwner,
	pub ceiling: u32,
	pub attempts: u32,
	pub deadline: DateTime<Utc>,
	pub preconditions: Option<Preconditions>,
	pub stopped: bool,
}

impl Budget {
	pub fn failure_delivery(attempt: AttemptId, now: DateTime<Utc>) -> Self {
		Self {
			unit: Unit::FailureDelivery { attempt },
			owner: RetryOwner::Operator,
			ceiling: 5,
			attempts: 0,
			deadline: now
				.checked_add_signed(Duration::minutes(15))
				.unwrap_or(DateTime::<Utc>::MAX_UTC),
			preconditions: None,
			stopped: false,
		}
	}

	/// Commit the updated budget together with the wake or Intervention.
	pub fn observe(
		&mut self,
		outcome: Outcome,
		current: Preconditions,
		now: DateTime<Utc>,
	) -> Action {
		if self.stopped {
			return Action::Stopped;
		}
		if matches!(self.unit,Unit::FailureDelivery {attempt}|Unit::JudgeReservation {attempt,..} if attempt!=current.attempt)
			|| outcome == Outcome::StaleGeneration
		{
			self.stopped = true;
			return Action::RetireObsolete;
		}
		if outcome == Outcome::AlreadyApplied {
			self.stopped = true;
			return Action::FinishReconciled;
		}
		let unchanged = self.preconditions == Some(current);
		self.preconditions = Some(current);
		if now >= self.deadline
			|| self.attempts >= self.ceiling
			|| matches!(
				outcome,
				Outcome::PermanentRefusal | Outcome::UnknownExternalEffect
			) {
			self.stopped = true;
			return Action::Intervene(self.owner);
		}
		if outcome == Outcome::ExternalDependencyPending && unchanged {
			return Action::WaitForChange;
		}
		self.attempts += 1;
		if outcome == Outcome::ExternalDependencyPending {
			Action::WaitForChange
		} else {
			Action::Retry
		}
	}
}

#[test]
fn a_lease_or_restart_cannot_replenish_a_business_retry_or_duplicate_intervention() {
	let now = Utc::now();
	let attempt = AttemptId::new();
	let current = Preconditions {
		attempt,
		home_terminal: None,
		owner: Uuid::new_v4(),
		generation: 4,
		cancelled: false,
	};
	let mut budget = Budget::failure_delivery(attempt, now);
	budget.ceiling = 2;
	let pending = Outcome::ExternalDependencyPending;
	assert_eq!(budget.observe(pending, current, now), Action::WaitForChange);
	let mut restored: Budget =
		serde_json::from_value(serde_json::to_value(&budget).unwrap()).unwrap();
	assert_eq!(
		restored.observe(pending, current, now),
		Action::WaitForChange
	);
	assert_eq!(restored, budget);
	let fault = Outcome::TransientDatabaseFault;
	assert_eq!(restored.observe(fault, current, now), Action::Retry);
	assert_eq!(
		restored.observe(fault, current, now),
		Action::Intervene(RetryOwner::Operator)
	);
	assert_eq!(restored.observe(fault, current, now), Action::Stopped);
	assert_eq!(
		budget.clone().observe(fault, current, budget.deadline),
		Action::Intervene(RetryOwner::Operator)
	);
	assert_eq!(
		budget
			.clone()
			.observe(Outcome::UnknownExternalEffect, current, now),
		Action::Intervene(RetryOwner::Operator)
	);
	assert_eq!(
		budget
			.clone()
			.observe(Outcome::AlreadyApplied, current, now),
		Action::FinishReconciled
	);
	assert_eq!(
		budget.observe(
			fault,
			Preconditions {
				attempt: AttemptId::new(),
				..current
			},
			now
		),
		Action::RetireObsolete
	);
}
