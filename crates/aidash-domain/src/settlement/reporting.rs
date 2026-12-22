//! Viewer-scoped pure status rollups shared by Conductor, Kanban, and
//! the App API / Reports of ADR 0247 and 0248 (#1868, #1902, ADR 0253).

use super::{
	failure::RetryClass,
	record::{PreStartDisposition, QueueItemDisposition, RunDisposition, SettlementOutcome},
};
use crate::{
	Error, Result,
	entities::TaskStatus,
	threads::kanban::{CardState, Column as KanbanColumn},
	topology::work_queue::QueueItemStatus,
};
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
			Some(SettlementOutcome::PreStartTermination { disposition, .. }) => match disposition {
				PreStartDisposition::Failed { .. } => CurrentWorkState::Failed,
				PreStartDisposition::Cancelled { .. } => CurrentWorkState::Cancelled,
				PreStartDisposition::Abandoned { .. } => CurrentWorkState::Abandoned,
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
		QueueItemStatus::Running => CurrentWorkState::Running,
		QueueItemStatus::Completed => CurrentWorkState::Completed,
		QueueItemStatus::Failed | QueueItemStatus::FoldConflict => CurrentWorkState::Failed,
		QueueItemStatus::Cancelled => CurrentWorkState::Cancelled,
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
		SettlementOutcome::PreStartTermination { disposition, .. } => {
			matches!(disposition, PreStartDisposition::Failed { .. })
		}
	}
}

/// Public failure code safe for cross-Node/list/report projections, matching
/// the `failure_public_code` column stored on `execution_task_settlements`.
pub fn settlement_failure_public_code(outcome: &SettlementOutcome) -> Option<&'static str> {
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
		}
		| SettlementOutcome::PreStartTermination {
			disposition: PreStartDisposition::Failed { failure },
			..
		} => Some(failure.public_code()),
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
		}
		| SettlementOutcome::PreStartTermination {
			disposition:
				PreStartDisposition::Cancelled { .. } | PreStartDisposition::Abandoned { .. },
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

/// Viewer-authorized summary of a stopped or failed Task surfaced by Reports
/// using only tier-3 safe public codes (#1736, #1868, ADR 0253).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StoppedWorkSummary {
	pub task_id: Uuid,
	pub thread_id: Uuid,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub failure_public_code: Option<String>,
	pub retry_class: RetryClass,
	#[serde(default)]
	pub tainted: bool,
}

/// Kanban column counts computed directly via [`CardState::column`] so Reports
/// and Kanban never duplicate column precedence (#1868, ADR 0253 Section 5.6).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct KanbanColumnCounts {
	pub planning: u64,
	pub your_turn: u64,
	pub doing: u64,
	pub stuck: u64,
	pub ended: u64,
}

impl KanbanColumnCounts {
	pub fn from_cards(cards: &[CardState]) -> Self {
		let mut counts = Self::default();
		for card in cards {
			match card.column() {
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

/// Deterministic, model-free viewer-scoped snapshot of work, settlements,
/// waits, taint markers, stopped work, Work Queue counts, and Kanban columns
/// consumed by Conductor and Reports (#1868, #1902, ADR 0253 Section 5.6).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReportSnapshot {
	pub scope: ViewerProjectionScope,
	pub rollup: WorkRollupSnapshot,
	pub kanban_columns: KanbanColumnCounts,
	pub stopped: Vec<StoppedWorkSummary>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub queue_counts: Option<QueueOutcomeCounts>,
}

/// Pure constructor for [`ReportSnapshot`] from already-authorized inputs.
pub fn build_report_snapshot(
	projection: &ScopedWorkProjection,
	cards: &[CardState],
	stopped: Vec<StoppedWorkSummary>,
	queue_counts: Option<QueueOutcomeCounts>,
) -> ReportSnapshot {
	ReportSnapshot {
		scope: projection.scope().clone(),
		rollup: build_rollup(projection),
		kanban_columns: KanbanColumnCounts::from_cards(cards),
		stopped,
		queue_counts,
	}
}
