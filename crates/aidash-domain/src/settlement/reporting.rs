//! Viewer-scoped pure status rollups shared by Conductor, Kanban, and
//! the App API / Reports of ADR 0247 and 0248 (#1868, #1902, ADR 0253).

use super::{
	failure::{BoundaryFailure, RetryClass},
	record::{
		ExternalEffectAcknowledgement, PreStartDisposition, PreStartTermination,
		QueueItemDisposition, RunDisposition, SettlementId, SettlementOutcome, SettlementRecord,
		UnstartedItemDisposition,
	},
};
use crate::{
	Error, Result,
	entities::TaskStatus,
	threads::kanban::{Column as KanbanColumn, Ending},
	topology::work_queue::QueueItemStatus,
};
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use uuid::Uuid;

/// Authorization context enforced by `server`/`aidash-application` before
/// calling [`build_rollup`]. Keeping viewer, placement, and policy revision
/// explicit prevents silently merging rows across authorization scopes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ViewerProjectionScope {
	pub viewer_id: String,
	pub placement_scope: String,
	pub policy_revision: i64,
	/// Unreachable Nodes omitted from visibility under ADR 0133.
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	pub silent_nodes: BTreeMap<String, u64>,
}

/// Work Queue progress counts separating completed, failed (including Fold
/// conflicts), and cancelled items while preserving `done` for backward
/// compatibility (`done == completed + failed + cancelled`) (#1902).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct QueueOutcomeCounts {
	pub done: u32,
	#[serde(default)]
	pub completed: u32,
	#[serde(default)]
	pub failed: u32,
	#[serde(default)]
	pub cancelled: u32,
	pub running: u32,
	pub left: u32,
}

/// Exhaustively classify Work Queue item statuses into [`QueueOutcomeCounts`].
/// `FoldConflict` counts as `failed`, and `done == completed + failed + cancelled` (#1902).
pub fn summarize_queue_items(
	statuses: impl IntoIterator<Item = QueueItemStatus>,
) -> QueueOutcomeCounts {
	let mut counts = QueueOutcomeCounts::default();
	for status in statuses {
		match status {
			QueueItemStatus::Completed => {
				counts.completed += 1;
				counts.done += 1;
			}
			QueueItemStatus::Failed | QueueItemStatus::FoldConflict => {
				counts.failed += 1;
				counts.done += 1;
			}
			QueueItemStatus::Cancelled => {
				counts.cancelled += 1;
				counts.done += 1;
			}
			QueueItemStatus::Running => counts.running += 1,
			QueueItemStatus::Pending
			| QueueItemStatus::WaitingSignIn
			| QueueItemStatus::WaitingApiKey
			| QueueItemStatus::WaitingOutage
			| QueueItemStatus::NeedsReconciliation => counts.left += 1,
		}
	}
	counts
}

/// Current state of one logical Task or Work Queue Item, kept separate from
/// historical failed attempts so retried successes are never double-counted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CurrentWorkState {
	Running,
	WaitingOnPerson,
	WaitingOnSystem,
	Completed,
	Failed,
	Cancelled,
	Abandoned,
}

/// Classify a Task's current state using its live [`TaskStatus`], wait flags,
/// and latest [`SettlementOutcome`] without conflating historical failed
/// attempts with a Task that is currently running or has succeeded on retry.
pub fn current_state_from_task_and_settlement(
	status: TaskStatus,
	waiting_on_person: bool,
	paused: bool,
	latest_settlement: Option<&SettlementOutcome>,
) -> CurrentWorkState {
	match status {
		TaskStatus::Open | TaskStatus::Claimed | TaskStatus::Running => {
			if waiting_on_person {
				CurrentWorkState::WaitingOnPerson
			} else if paused {
				CurrentWorkState::WaitingOnSystem
			} else {
				CurrentWorkState::Running
			}
		}
		TaskStatus::Blocked => {
			if waiting_on_person {
				CurrentWorkState::WaitingOnPerson
			} else {
				CurrentWorkState::WaitingOnSystem
			}
		}
		TaskStatus::Failed => CurrentWorkState::Failed,
		TaskStatus::Cancelled => CurrentWorkState::Cancelled,
		TaskStatus::Abandoned => CurrentWorkState::Abandoned,
		TaskStatus::Completed => match latest_settlement {
			None => CurrentWorkState::Completed,
			Some(
				SettlementOutcome::RunAttempt { disposition, .. }
				| SettlementOutcome::TaskAttempt { disposition, .. },
			) => match disposition {
				RunDisposition::Completed { .. } => CurrentWorkState::Completed,
				RunDisposition::Cancelled { .. } => CurrentWorkState::Cancelled,
				RunDisposition::CouldNot { .. }
				| RunDisposition::GoalImpossible { .. }
				| RunDisposition::BudgetStop
				| RunDisposition::OrphanedWork { .. }
				| RunDisposition::Failed { .. } => CurrentWorkState::Failed,
			},
			Some(SettlementOutcome::QueueItemAttempt { disposition, .. }) => match disposition {
				QueueItemDisposition::Completed { .. } => CurrentWorkState::Completed,
				QueueItemDisposition::Cancelled { .. } => CurrentWorkState::Cancelled,
				QueueItemDisposition::CouldNot { .. }
				| QueueItemDisposition::GoalImpossible { .. }
				| QueueItemDisposition::Failed { .. } => CurrentWorkState::Failed,
			},
			Some(SettlementOutcome::PreStartTermination { end }) => match end {
				PreStartTermination::Task {
					disposition: PreStartDisposition::Failed { .. },
					..
				}
				| PreStartTermination::QueueItem {
					disposition: UnstartedItemDisposition::Failed { .. },
					..
				} => CurrentWorkState::Failed,
				PreStartTermination::Task {
					disposition: PreStartDisposition::Cancelled { .. },
					..
				}
				| PreStartTermination::QueueItem {
					disposition: UnstartedItemDisposition::Cancelled { .. },
					..
				} => CurrentWorkState::Cancelled,
				PreStartTermination::Task {
					disposition: PreStartDisposition::Abandoned { .. },
					..
				} => CurrentWorkState::Abandoned,
			},
		},
	}
}

/// Classify a Work Queue item's current state, treating `FoldConflict` as failed.
pub fn current_state_from_queue_item(status: QueueItemStatus) -> CurrentWorkState {
	match status {
		QueueItemStatus::Pending
		| QueueItemStatus::WaitingOutage
		| QueueItemStatus::NeedsReconciliation => CurrentWorkState::WaitingOnSystem,
		// Only a person can sign in to an external account or give its key.
		QueueItemStatus::WaitingSignIn | QueueItemStatus::WaitingApiKey => {
			CurrentWorkState::WaitingOnPerson
		}
		QueueItemStatus::Running => CurrentWorkState::Running,
		QueueItemStatus::Completed => CurrentWorkState::Completed,
		QueueItemStatus::Failed | QueueItemStatus::FoldConflict => CurrentWorkState::Failed,
		QueueItemStatus::Cancelled => CurrentWorkState::Cancelled,
	}
}

/// A Work Queue item is one piece of work however many Tasks its attempts and
/// Participants take, so its state is the queue's. While it runs, a person or
/// a pause that holds the current attempt shows as it does for a Task.
pub fn current_state_of_running_item(
	status: QueueItemStatus,
	waiting_on_person: bool,
	paused: bool,
) -> CurrentWorkState {
	match current_state_from_queue_item(status) {
		CurrentWorkState::Running if waiting_on_person => CurrentWorkState::WaitingOnPerson,
		CurrentWorkState::Running if paused => CurrentWorkState::WaitingOnSystem,
		state => state,
	}
}

/// Whether a committed [`SettlementOutcome`] represents a failed attempt for
/// `historical_failed_attempts` accounting (distinct from `Cancelled`/`Abandoned`).
pub fn is_failed_settlement(outcome: &SettlementOutcome) -> bool {
	match outcome {
		SettlementOutcome::RunAttempt { disposition, .. }
		| SettlementOutcome::TaskAttempt { disposition, .. } => matches!(
			disposition,
			RunDisposition::CouldNot { .. }
				| RunDisposition::GoalImpossible { .. }
				| RunDisposition::BudgetStop
				| RunDisposition::OrphanedWork { .. }
				| RunDisposition::Failed { .. }
		),
		SettlementOutcome::QueueItemAttempt { disposition, .. } => matches!(
			disposition,
			QueueItemDisposition::CouldNot { .. }
				| QueueItemDisposition::GoalImpossible { .. }
				| QueueItemDisposition::Failed { .. }
		),
		SettlementOutcome::PreStartTermination { end } => end.failure().is_some(),
	}
}

/// Public failure code safe for cross-Node/list/report projections, matching
/// the `failure_public_code` column stored on `execution_task_settlements`.
pub fn settlement_failure_public_code(outcome: &SettlementOutcome) -> Option<&'static str> {
	settlement_failure(outcome).map(BoundaryFailure::public_code)
}

/// The technical failure that ended `outcome`. A logical end has none.
pub fn settlement_failure(outcome: &SettlementOutcome) -> Option<&BoundaryFailure> {
	match outcome {
		SettlementOutcome::RunAttempt {
			disposition: RunDisposition::Failed { failure },
			..
		}
		| SettlementOutcome::TaskAttempt {
			disposition: RunDisposition::Failed { failure },
			..
		}
		| SettlementOutcome::QueueItemAttempt {
			disposition: QueueItemDisposition::Failed { failure },
			..
		} => Some(failure),
		SettlementOutcome::PreStartTermination { end } => end.failure(),
		SettlementOutcome::RunAttempt {
			disposition:
				RunDisposition::Completed { .. }
				| RunDisposition::CouldNot { .. }
				| RunDisposition::GoalImpossible { .. }
				| RunDisposition::BudgetStop
				| RunDisposition::Cancelled { .. }
				| RunDisposition::OrphanedWork { .. },
			..
		}
		| SettlementOutcome::TaskAttempt {
			disposition:
				RunDisposition::Completed { .. }
				| RunDisposition::CouldNot { .. }
				| RunDisposition::GoalImpossible { .. }
				| RunDisposition::BudgetStop
				| RunDisposition::Cancelled { .. }
				| RunDisposition::OrphanedWork { .. },
			..
		}
		| SettlementOutcome::QueueItemAttempt {
			disposition:
				QueueItemDisposition::Completed { .. }
				| QueueItemDisposition::CouldNot { .. }
				| QueueItemDisposition::GoalImpossible { .. }
				| QueueItemDisposition::Cancelled { .. },
			..
		} => None,
	}
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkItemRollupInput {
	pub current_state: CurrentWorkState,
	pub tainted: bool,
	pub historical_failed_attempts: u64,
}

/// Viewer-scoped collection of already-authorized display inputs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopedWorkProjection {
	scope: ViewerProjectionScope,
	items: Vec<WorkItemRollupInput>,
}

impl ScopedWorkProjection {
	pub fn new(scope: ViewerProjectionScope, items: Vec<WorkItemRollupInput>) -> Result<Self> {
		if scope.viewer_id.trim().is_empty() || scope.placement_scope.trim().is_empty() {
			return Err(Error::Invalid(
				"ViewerProjectionScope requires non-empty viewer_id and placement_scope".into(),
			));
		}
		Ok(Self { scope, items })
	}

	pub fn scope(&self) -> &ViewerProjectionScope {
		&self.scope
	}

	pub fn items(&self) -> &[WorkItemRollupInput] {
		&self.items
	}
}

/// Authoritative deterministic status rollup shared across Conductor, Kanban,
/// and the built-in Reports App API (#1868, #1902).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkRollupSnapshot {
	pub total: u64,
	pub running: u64,
	pub waiting_on_person: u64,
	pub waiting_on_system: u64,
	pub completed: u64,
	pub failed: u64,
	pub cancelled: u64,
	pub abandoned: u64,
	pub tainted: u64,
	/// Historical failed attempts across all items, separate from current `failed`.
	pub historical_failed_attempts: u64,
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	pub silent_nodes: BTreeMap<String, u64>,
}

/// Pure, model-free rollup over viewer-scoped authorized inputs.
pub fn build_rollup(projection: &ScopedWorkProjection) -> WorkRollupSnapshot {
	let mut snapshot = WorkRollupSnapshot {
		silent_nodes: projection.scope.silent_nodes.clone(),
		..Default::default()
	};
	for item in &projection.items {
		snapshot.total += 1;
		match item.current_state {
			CurrentWorkState::Running => snapshot.running += 1,
			CurrentWorkState::WaitingOnPerson => snapshot.waiting_on_person += 1,
			CurrentWorkState::WaitingOnSystem => snapshot.waiting_on_system += 1,
			CurrentWorkState::Completed => snapshot.completed += 1,
			CurrentWorkState::Failed => snapshot.failed += 1,
			CurrentWorkState::Cancelled => snapshot.cancelled += 1,
			CurrentWorkState::Abandoned => snapshot.abandoned += 1,
		}
		if item.tainted {
			snapshot.tainted += 1;
		}
		snapshot.historical_failed_attempts += item.historical_failed_attempts;
	}
	snapshot
}

/// How the latest attempt of a piece of work ended, without its private text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SettledDisposition {
	Completed,
	CouldNot,
	GoalImpossible,
	BudgetStop,
	Cancelled,
	OrphanedWork,
	Failed,
	Abandoned,
}

impl SettledDisposition {
	pub fn of(outcome: &SettlementOutcome) -> Self {
		match outcome {
			SettlementOutcome::RunAttempt { disposition, .. }
			| SettlementOutcome::TaskAttempt { disposition, .. } => match disposition {
				RunDisposition::Completed { .. } => Self::Completed,
				RunDisposition::CouldNot { .. } => Self::CouldNot,
				RunDisposition::GoalImpossible { .. } => Self::GoalImpossible,
				RunDisposition::BudgetStop => Self::BudgetStop,
				RunDisposition::Cancelled { .. } => Self::Cancelled,
				RunDisposition::OrphanedWork { .. } => Self::OrphanedWork,
				RunDisposition::Failed { .. } => Self::Failed,
			},
			SettlementOutcome::QueueItemAttempt { disposition, .. } => match disposition {
				QueueItemDisposition::Completed { .. } => Self::Completed,
				QueueItemDisposition::CouldNot { .. } => Self::CouldNot,
				QueueItemDisposition::GoalImpossible { .. } => Self::GoalImpossible,
				QueueItemDisposition::Cancelled { .. } => Self::Cancelled,
				QueueItemDisposition::Failed { .. } => Self::Failed,
			},
			SettlementOutcome::PreStartTermination { end } => match end {
				PreStartTermination::Task {
					disposition: PreStartDisposition::Failed { .. },
					..
				}
				| PreStartTermination::QueueItem {
					disposition: UnstartedItemDisposition::Failed { .. },
					..
				} => Self::Failed,
				PreStartTermination::Task {
					disposition: PreStartDisposition::Cancelled { .. },
					..
				}
				| PreStartTermination::QueueItem {
					disposition: UnstartedItemDisposition::Cancelled { .. },
					..
				} => Self::Cancelled,
				PreStartTermination::Task {
					disposition: PreStartDisposition::Abandoned { .. },
					..
				} => Self::Abandoned,
			},
		}
	}
}

/// The Goal Judgment that decided a settlement. The verdict's evidence and
/// reasons stay with the Task.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct JudgmentRef {
	pub verdict_id: Uuid,
	pub goal_revision: u64,
}

/// What a report may say about one stored settlement (disclosure tier 3 of
/// ADR 0253). A caller builds it only after the viewer may read the Run that
/// settled.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SettlementFacts {
	pub settlement_id: SettlementId,
	pub disposition: SettledDisposition,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub failure_public_code: Option<String>,
	/// The class that holds now: work with an unanswered external call waits
	/// for a person, as in the Goal view.
	pub retry_class: RetryClass,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub judgment: Option<JudgmentRef>,
	pub settled_at: DateTime<Utc>,
}

impl SettlementFacts {
	pub fn new(record: &SettlementRecord, answered: &[ExternalEffectAcknowledgement]) -> Self {
		Self {
			settlement_id: record.id(),
			disposition: SettledDisposition::of(record.outcome()),
			failure_public_code: settlement_failure_public_code(record.outcome())
				.map(str::to_owned),
			retry_class: record.effective_retry_class(answered),
			judgment: record.outcome().verdict_ref().map(|verdict| JudgmentRef {
				verdict_id: verdict.verdict_id(),
				goal_revision: verdict.goal_revision(),
			}),
			settled_at: record.settled_at(),
		}
	}
}

/// How the latest readable attempts ended, one count per piece of work. Work
/// that is running again is not counted by its earlier end.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SettledOutcomeCounts {
	/// Completed because a Goal Judgment accepted it.
	pub judged_complete: u64,
	/// Completed without a Goal Judgment.
	pub completed_unjudged: u64,
	pub could_not: u64,
	pub goal_impossible: u64,
	pub budget_stop: u64,
	pub orphaned_work: u64,
	pub failed: u64,
	pub cancelled: u64,
	pub abandoned: u64,
}

impl SettledOutcomeCounts {
	pub fn record(&mut self, facts: &SettlementFacts) {
		let count = match facts.disposition {
			SettledDisposition::Completed if facts.judgment.is_some() => &mut self.judged_complete,
			SettledDisposition::Completed => &mut self.completed_unjudged,
			SettledDisposition::CouldNot => &mut self.could_not,
			SettledDisposition::GoalImpossible => &mut self.goal_impossible,
			SettledDisposition::BudgetStop => &mut self.budget_stop,
			SettledDisposition::OrphanedWork => &mut self.orphaned_work,
			SettledDisposition::Failed => &mut self.failed,
			SettledDisposition::Cancelled => &mut self.cancelled,
			SettledDisposition::Abandoned => &mut self.abandoned,
		};
		*count += 1;
	}
}

impl std::ops::AddAssign for SettledOutcomeCounts {
	fn add_assign(&mut self, other: Self) {
		self.judged_complete += other.judged_complete;
		self.completed_unjudged += other.completed_unjudged;
		self.could_not += other.could_not;
		self.goal_impossible += other.goal_impossible;
		self.budget_stop += other.budget_stop;
		self.orphaned_work += other.orphaned_work;
		self.failed += other.failed;
		self.cancelled += other.cancelled;
		self.abandoned += other.abandoned;
	}
}

/// Deliverables of the work the viewer may read.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DeliverableCounts {
	pub produced: u64,
	/// Those with a confirmed taint on them or on something they were made from.
	pub tainted: u64,
}

impl std::ops::AddAssign for DeliverableCounts {
	fn add_assign(&mut self, other: Self) {
		self.produced += other.produced;
		self.tainted += other.tainted;
	}
}

/// Why a Card stands in the Stuck column.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
	Paused,
	Failed,
	Blocked,
}

impl StopReason {
	/// The reason of a Card the Kanban put in Stuck. A pause comes first: the
	/// attempt that is paused has not failed, whatever an earlier one did.
	pub fn of_stuck(paused: bool, root: TaskStatus) -> Self {
		if paused {
			Self::Paused
		} else if root == TaskStatus::Failed {
			Self::Failed
		} else {
			Self::Blocked
		}
	}
}

/// One Card in the Stuck column.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StoppedCardSummary {
	pub thread_id: Uuid,
	pub root_task_id: Uuid,
	/// Set on a Duty Card. The Kanban stacks those apart from its columns, so
	/// they are not part of `kanban_columns.stuck`.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub duty_id: Option<Uuid>,
	pub reason: StopReason,
	/// How the Root's current attempt ended. Absent unless `reason` is `failed`.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub settlement: Option<SettlementFacts>,
	/// When the failed Thread closes by itself if nobody writes in it.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub closes_at: Option<DateTime<Utc>>,
	#[serde(default)]
	pub tainted: bool,
}

/// One Task or Work Queue item whose current state is failed, on any Card.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FailedWorkSummary {
	pub thread_id: Uuid,
	/// Absent for a queue item whose Task the viewer cannot read, or that
	/// failed before it got one.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub task_id: Option<Uuid>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub queue: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub item_id: Option<String>,
	/// Absent when the viewer cannot read a Run this end rests on.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub settlement: Option<SettlementFacts>,
	#[serde(default)]
	pub tainted: bool,
}

/// Cards the Kanban no longer shows because they ended more than
/// [`crate::threads::kanban::RECENT_DAYS`] days ago.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EndedCardHistory {
	pub completed: u64,
	pub cancelled: u64,
	pub abandoned: u64,
}

impl EndedCardHistory {
	pub fn record(&mut self, ending: Ending) {
		match ending {
			Ending::Completed => self.completed += 1,
			Ending::Cancelled => self.cancelled += 1,
			Ending::Abandoned => self.abandoned += 1,
		}
	}
}

/// Cards per Kanban column. The columns come from the Kanban's own decision
/// for the same viewer, so a report and the board never disagree.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct KanbanColumnCounts {
	pub planning: u64,
	pub your_turn: u64,
	pub doing: u64,
	pub stuck: u64,
	pub ended: u64,
}

impl FromIterator<KanbanColumn> for KanbanColumnCounts {
	fn from_iter<I: IntoIterator<Item = KanbanColumn>>(columns: I) -> Self {
		let mut counts = Self::default();
		for column in columns {
			match column {
				KanbanColumn::Planning => counts.planning += 1,
				KanbanColumn::YourTurn => counts.your_turn += 1,
				KanbanColumn::Doing => counts.doing += 1,
				KanbanColumn::Stuck => counts.stuck += 1,
				KanbanColumn::Ended => counts.ended += 1,
			}
		}
		counts
	}
}

/// What one viewer may know of the work on a Node, for the App API and the
/// Reports app (#1868, #1902, ADR 0253 Section 5.6). It is computed per read
/// and per viewer, and never stored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReportSnapshot {
	pub scope: ViewerProjectionScope,
	/// Current work on the Cards the Kanban shows, Duty Cards included.
	pub rollup: WorkRollupSnapshot,
	pub outcomes: SettledOutcomeCounts,
	pub deliverables: DeliverableCounts,
	pub kanban_columns: KanbanColumnCounts,
	pub stopped: Vec<StoppedCardSummary>,
	pub failed: Vec<FailedWorkSummary>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub queue_counts: Option<QueueOutcomeCounts>,
	pub history: EndedCardHistory,
}
