//! Read-only projections of Journal state and current dispatch/Run observations (ADR 0231).
use super::{
	DispatchAdmission, InterventionHold, ProfileHoldRecord, QueueItemRecord, QueueItemStatus,
	SharedOutageHold, SignInHold, WorkQueueState,
	execution::{ItemExecution, ItemParticipant, ItemParticipantStatus, ItemPhase},
};
use crate::{
	run_state::WaitResolverSummary, settlement::QueueAdmissionDecision,
	topology::team::deadlock::ProgressOwner,
};
use chrono::{DateTime, Utc};
use std::collections::BTreeMap;
use uuid::Uuid;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QueueAdmissionWait {
	QueueClosed,
	CircuitBreakerOpen,
	InterventionHold(InterventionHold),
	SignInHold(SignInHold),
	OutageHold(SharedOutageHold),
	BudgetRefused,
	CapacityWaiting,
	DispatchHoldUntil {
		until: DateTime<Utc>,
	},
	ConcurrencyWindowFull {
		running: usize,
		limit: usize,
	},
	/// An input of the item carries an unresolved Deliverable Taint.
	TaintedInput,
	/// The Pilot Gate holds the item until its sample is verified or somebody
	/// decides.
	PilotGate(Box<QueueAdmissionDecision>),
}

impl WorkQueueState {
	/// The same ordered gates drive dispatch and explain a blocked admission.
	pub(super) fn dispatch_slots(
		&self,
		admission: DispatchAdmission,
	) -> Result<usize, QueueAdmissionWait> {
		use QueueAdmissionWait::*;
		if self.stopped {
			return Err(QueueClosed);
		}
		if self.circuit_breaker.hold.is_some() {
			return Err(CircuitBreakerOpen);
		}
		if self.intervention_hold.held {
			return Err(InterventionHold(self.intervention_hold.clone()));
		}
		if let Some(hold) = &self.sign_in_hold {
			return Err(SignInHold(hold.clone()));
		}
		if let Some(hold) = &self.outage_hold {
			return Err(OutageHold(hold.clone()));
		}
		if admission.budget_refused {
			return Err(BudgetRefused);
		}
		if admission.capacity_waiting {
			return Err(CapacityWaiting);
		}
		if let Some(until) = self.scaler.dispatch_hold_until
			&& admission.now < until
		{
			return Err(DispatchHoldUntil { until });
		}
		let limit = self.scaler.effective_limit() as usize;
		let running = self.running_count();
		if running >= limit {
			return Err(ConcurrencyWindowFull { running, limit });
		}
		Ok(limit - running)
	}

	pub fn admission_wait(&self, admission: DispatchAdmission) -> Option<QueueAdmissionWait> {
		self.dispatch_slots(admission).err()
	}

	/// What holds this one item, apart from the queue as a whole. An ID that no
	/// item has asks for a new item.
	pub(super) fn item_wait(
		&self,
		item_id: &str,
		now: DateTime<Utc>,
	) -> Option<QueueAdmissionWait> {
		if self.taint_held.contains(item_id) {
			return Some(QueueAdmissionWait::TaintedInput);
		}
		match self.pilot_admission(item_id, now)? {
			QueueAdmissionDecision::Admit(_) => None,
			decision => Some(QueueAdmissionWait::PilotGate(Box::new(decision))),
		}
	}

	/// Snapshot-only view. Budget and capacity refusals are external observations.
	pub fn admission_wait_at(&self, now: DateTime<Utc>) -> Option<QueueAdmissionWait> {
		self.admission_wait(snapshot_admission(now))
	}
}

fn snapshot_admission(now: DateTime<Utc>) -> DispatchAdmission {
	DispatchAdmission {
		now,
		budget_refused: false,
		capacity_waiting: false,
	}
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ParticipantWaitResolver {
	Run(WaitResolverSummary),
	Ask {
		request_id: String,
		target: String,
	},
	/// Work delivery to this Task, including an exchange with no named upstream holder.
	UpstreamExchange {
		task: Uuid,
		blockers: Vec<String>,
	},
	RetryPending,
	Returned,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ParticipantActivity {
	Runnable,
	Suspended(ParticipantWaitResolver),
	Terminal,
}

impl ItemParticipant {
	/// Only the current Run can own a pause. Diagnostic wait_reason is never a gate.
	pub fn activity(
		&self,
		exec: &ItemExecution,
		runs: &BTreeMap<Uuid, WaitResolverSummary>,
	) -> ParticipantActivity {
		use ItemParticipantStatus::*;
		use ParticipantActivity::{Runnable, Suspended, Terminal};
		use ParticipantWaitResolver as Wait;
		match self.status {
			Completed | Failed | Cancelled => Terminal,
			RetryPending => Suspended(Wait::RetryPending),
			Returned => Suspended(Wait::Returned),
			Working | Waiting => {
				if let Some(summary) = self.run.and_then(|id| runs.get(&id)) {
					return Suspended(Wait::Run(summary.clone()));
				}
				if self.status == Working {
					return Runnable;
				}
				if let Some(ask) = exec
					.open_requests
					.iter()
					.find(|r| r.asker == self.name && r.asker_task == self.task)
				{
					return Suspended(Wait::Ask {
						request_id: ask.request_id.clone(),
						target: ask.target.clone(),
					});
				}
				Suspended(Wait::UpstreamExchange {
					task: self.task,
					blockers: exec.work.waiting_for(&self.name),
				})
			}
		}
	}
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ItemWaitResolver {
	QueueAdmission(QueueAdmissionWait),
	OutageHold {
		profile: Option<String>,
		resets_at: Option<DateTime<Utc>>,
	},
	/// Every profile hold this item still waits for. Other items keep running.
	ProfileHolds(Vec<ProfileHoldRecord>),
	ReconciliationRequired,
	AwaitingCorrection,
	AwaitingRecovery,
	JudgmentHold {
		/// Older holds carry no proven cause.
		cause: Option<crate::goal::machine::HoldCause>,
		judge_until: Option<DateTime<Utc>>,
		generation: u64,
	},
	/// No attempt holds the item. The next judge pass reserves a generation.
	ReadyToJudge {
		generation: u64,
	},
	/// A judge pass holds a bounded lease on this generation.
	JudgeLeased {
		generation: u64,
		until: DateTime<Utc>,
	},
	/// The lease expired with no durable receipt. The original dispatch may
	/// still have reached the provider, so only same-attempt reconciliation
	/// may proceed. This is never an invitation to call the provider again.
	JudgeDispatchUnknown {
		generation: u64,
		lease_expired_at: DateTime<Utc>,
	},
	/// A durable receipt for this generation exists. The judge pass settles
	/// from it without another provider call.
	JudgeReceiptRecorded {
		generation: u64,
	},
	AwaitingFold,
	PendingCrossQueue {
		target_queue: String,
		is_back: bool,
	},
	OpenRequests {
		count: usize,
	},
	ParticipantActivity(BTreeMap<String, ParticipantWaitResolver>),
	DeferredNotices {
		count: usize,
	},
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ItemActivity {
	Runnable,
	Suspended(ItemWaitResolver),
	Terminal,
}

impl WorkQueueState {
	/// Snapshot-only view, as for [Self::admission_wait_at]. A judge receipt
	/// is likewise an external observation, so none is assumed.
	pub fn item_activity(
		&self,
		item: &QueueItemRecord,
		exec: Option<&ItemExecution>,
		runs: &BTreeMap<Uuid, WaitResolverSummary>,
		now: DateTime<Utc>,
	) -> ItemActivity {
		self.item_activity_with_admission(item, exec, runs, snapshot_admission(now), None)
	}

	/// `judge_receipt` is the generation of a durable judge receipt replayed
	/// for the item's current attempt. A receipt for another generation is a
	/// late reply and settles nothing.
	pub fn item_activity_with_admission(
		&self,
		item: &QueueItemRecord,
		exec: Option<&ItemExecution>,
		runs: &BTreeMap<Uuid, WaitResolverSummary>,
		admission: DispatchAdmission,
		judge_receipt: Option<u64>,
	) -> ItemActivity {
		use ItemActivity::{Runnable, Suspended, Terminal};
		use ItemWaitResolver as Wait;
		use QueueItemStatus::*;
		if exec.is_some_and(|e| e.phase.is_terminal()) {
			return Terminal;
		}
		match item.status {
			Completed | Failed | FoldConflict | Cancelled => return Terminal,
			NeedsReconciliation => return Suspended(Wait::ReconciliationRequired),
			WaitingSignIn | WaitingApiKey | WaitingOutage if !item.held_by_hold_ids.is_empty() => {
				return Suspended(Wait::ProfileHolds(
					self.profile_holds
						.iter()
						.filter(|hold| item.held_by_hold_ids.contains(&hold.hold_id))
						.cloned()
						.collect(),
				));
			}
			WaitingSignIn | WaitingApiKey => return Suspended(Wait::AwaitingRecovery),
			WaitingOutage => {
				if let Some(hold) = &self.sign_in_hold {
					return Suspended(Wait::QueueAdmission(QueueAdmissionWait::SignInHold(
						hold.clone(),
					)));
				}
				let hold = self.outage_hold.as_ref();
				return Suspended(Wait::OutageHold {
					profile: hold.map(|h| h.dependency_scope.clone()),
					resets_at: hold.and_then(|h| h.reset_at.as_deref()?.parse().ok()),
				});
			}
			Pending | Running => {}
		}
		let generation = exec.map_or(0, |e| e.judge_generation);
		if item.judgment_hold {
			return Suspended(Wait::JudgmentHold {
				cause: exec
					.and_then(|e| e.judgment_hold_cause)
					.or(item.judgment_hold_cause),
				judge_until: exec.and_then(|e| e.judge_until),
				generation,
			});
		}
		let correction_ready = exec.is_some_and(ItemExecution::correction_ready);
		if item.awaiting_correction && !correction_ready {
			return Suspended(Wait::AwaitingCorrection);
		}
		if item.slot_parked && !item.resume_authorized {
			return Suspended(Wait::AwaitingRecovery);
		}
		let admission_activity = || {
			if item.status == Pending
				&& let Some(wait) = self
					.admission_wait(admission)
					.or_else(|| self.item_wait(&item.item_id, admission.now))
			{
				return Suspended(Wait::QueueAdmission(wait));
			}
			Runnable
		};
		let Some(exec) = exec else {
			return admission_activity();
		};
		match exec.phase {
			ItemPhase::Pending => admission_activity(),
			ItemPhase::WaitingForCorrection if correction_ready => admission_activity(),
			// A released item keeps its recovery phase until it takes a slot.
			ItemPhase::Running | ItemPhase::WaitingForRecovery if item.status == Pending => {
				admission_activity()
			}
			// The Conductor's transition pass owns this item next.
			ItemPhase::Running if !self.stopped && exec.transition_due() => Runnable,
			ItemPhase::Running => exec.running_activity(runs),
			ItemPhase::WaitingForRecovery => Suspended(Wait::AwaitingRecovery),
			ItemPhase::ReadyToJudge => Suspended(exec.judge_wait(judge_receipt, admission.now)),
			ItemPhase::AwaitingFold => Suspended(Wait::AwaitingFold),
			ItemPhase::ReadyForCrossQueue => Suspended(match &exec.pending_cross_queue {
				Some(pass) => Wait::PendingCrossQueue {
					target_queue: pass.target_queue.clone(),
					is_back: pass.is_back,
				},
				None => Wait::ReconciliationRequired,
			}),
			ItemPhase::WaitingForCorrection => Suspended(Wait::AwaitingCorrection),
			ItemPhase::JudgmentHold => Suspended(Wait::JudgmentHold {
				cause: exec.judgment_hold_cause.or(item.judgment_hold_cause),
				judge_until: exec.judge_until,
				generation,
			}),
			ItemPhase::Completed | ItemPhase::Failed | ItemPhase::Cancelled => Terminal,
		}
	}
}

impl ItemExecution {
	/// The same lease and receipt evidence the judge pass uses to pick a candidate.
	fn judge_wait(&self, receipt: Option<u64>, now: DateTime<Utc>) -> ItemWaitResolver {
		let generation = self.judge_generation;
		match self.judge_until {
			_ if receipt == Some(generation) => {
				ItemWaitResolver::JudgeReceiptRecorded { generation }
			}
			None => ItemWaitResolver::ReadyToJudge { generation },
			Some(until) if now < until => ItemWaitResolver::JudgeLeased { generation, until },
			Some(lease_expired_at) => ItemWaitResolver::JudgeDispatchUnknown {
				generation,
				lease_expired_at,
			},
		}
	}

	fn running_activity(&self, runs: &BTreeMap<Uuid, WaitResolverSummary>) -> ItemActivity {
		let mut waits = BTreeMap::new();
		for (name, participant) in &self.participants {
			match participant.activity(self, runs) {
				ParticipantActivity::Runnable => return ItemActivity::Runnable,
				ParticipantActivity::Terminal => continue,
				ParticipantActivity::Suspended(wait) => {
					waits.insert(name.clone(), wait);
				}
			}
		}
		ItemActivity::Suspended(if !self.open_requests.is_empty() {
			ItemWaitResolver::OpenRequests {
				count: self.open_requests.len(),
			}
		} else if !waits.is_empty() {
			ItemWaitResolver::ParticipantActivity(waits)
		} else if !self.deferred_notices.is_empty() {
			ItemWaitResolver::DeferredNotices {
				count: self.deferred_notices.len(),
			}
		} else {
			return ItemActivity::Runnable;
		})
	}
}

impl From<&ParticipantWaitResolver> for ProgressOwner {
	fn from(wait: &ParticipantWaitResolver) -> Self {
		match wait {
			ParticipantWaitResolver::Run(summary) => Self::Resolver(summary.clone()),
			ParticipantWaitResolver::Ask { .. }
			| ParticipantWaitResolver::UpstreamExchange { .. }
			| ParticipantWaitResolver::RetryPending
			| ParticipantWaitResolver::Returned => Self::WorkQueueWait,
		}
	}
}

impl From<&ItemWaitResolver> for ProgressOwner {
	fn from(_: &ItemWaitResolver) -> Self {
		// A participant's Run owns its own graph node, not the whole item.
		Self::WorkQueueWait
	}
}

impl From<&ParticipantActivity> for ProgressOwner {
	fn from(activity: &ParticipantActivity) -> Self {
		match activity {
			ParticipantActivity::Runnable => Self::Runnable,
			ParticipantActivity::Terminal => Self::Terminal,
			ParticipantActivity::Suspended(wait) => wait.into(),
		}
	}
}

impl From<&ItemActivity> for ProgressOwner {
	fn from(activity: &ItemActivity) -> Self {
		match activity {
			ItemActivity::Runnable => Self::Runnable,
			ItemActivity::Terminal => Self::Terminal,
			ItemActivity::Suspended(wait) => wait.into(),
		}
	}
}

#[cfg(test)]
mod tests;
