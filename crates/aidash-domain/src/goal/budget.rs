//! Evidence-gated `NotYetBudget` and ADR 0213 work-lineage `HandoffRetryBudget` (ADR 0238).

use super::{
	JudgingProgress, evidence::ProgressEvidenceFingerprint, scope::GoalRevision,
	settlement::LogicalJudgmentKey,
};
use crate::{Error, Result};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

/// Concrete identity of a human request whose answer can resume a paused budget or Hold.
#[derive(
	Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(transparent)]
pub struct HumanRequestId(pub Uuid);

/// Default ADR 0213 retry limit across a work lineage.
pub const DEFAULT_HANDOFF_RETRY_LIMIT: u8 = 3;

/// Selects whether stalled-progress resets apply (`Standalone`) or only total
/// rounds are enforced (`WorkQueueItem`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum BudgetMode {
	Standalone,
	WorkQueueItem,
}

/// Configured limits for [`NotYetBudget`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct NotYetLimits {
	pub max_stalled: u8,
	pub max_total: u8,
}

impl NotYetLimits {
	pub const STANDALONE: Self = Self {
		max_stalled: 3,
		max_total: 6,
	};
	pub const WORK_QUEUE: Self = Self {
		max_stalled: 3,
		max_total: 3,
	};
}

/// Reason a [`NotYetBudget`] stopped permitting automatic continuation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum NotYetExhaustion {
	Stalled,
	Total,
}

/// Result of recording a `not_yet` verdict against a [`NotYetBudget`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotYetOutcome {
	Continue { stalled: u8, total: u8 },
	DuplicateIgnored,
	Exhausted { reason: NotYetExhaustion },
}

/// Revision-scoped `not_yet` budget immune to arbitrary tool activity and
/// duplicate verdict delivery (ADR 0238, #1507).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotYetBudget {
	goal_revision: GoalRevision,
	mode: BudgetMode,
	limits: NotYetLimits,
	stalled: u8,
	total: u8,
	extra_cycles_granted: u8,
	last_progress: Option<ProgressEvidenceFingerprint>,
	counted_keys: BTreeSet<String>,
	consumed_human_answers: BTreeSet<HumanRequestId>,
}

impl NotYetBudget {
	pub fn standalone(goal_revision: GoalRevision) -> Self {
		Self::new(
			goal_revision,
			BudgetMode::Standalone,
			NotYetLimits::STANDALONE,
		)
	}

	pub fn work_queue_item(goal_revision: GoalRevision) -> Self {
		Self::new(
			goal_revision,
			BudgetMode::WorkQueueItem,
			NotYetLimits::WORK_QUEUE,
		)
	}

	pub fn new(goal_revision: GoalRevision, mode: BudgetMode, limits: NotYetLimits) -> Self {
		Self {
			goal_revision,
			mode,
			limits,
			stalled: 0,
			total: 0,
			extra_cycles_granted: 0,
			last_progress: None,
			counted_keys: BTreeSet::new(),
			consumed_human_answers: BTreeSet::new(),
		}
	}

	/// Migrate legacy Standalone `JudgingProgress`, treating
	/// `consecutive_not_yet` as the initial `total` lower bound.
	pub fn from_legacy_progress(progress: &JudgingProgress, goal_revision: GoalRevision) -> Self {
		let mut budget = Self::standalone(goal_revision);
		budget.total = progress.consecutive_not_yet;
		budget
	}

	pub const fn goal_revision(&self) -> GoalRevision {
		self.goal_revision
	}

	pub const fn mode(&self) -> BudgetMode {
		self.mode
	}

	pub const fn limits(&self) -> NotYetLimits {
		self.limits
	}

	pub const fn stalled(&self) -> u8 {
		self.stalled
	}

	pub const fn total(&self) -> u8 {
		self.total
	}

	pub const fn effective_max_total(&self) -> u8 {
		self.limits
			.max_total
			.saturating_add(self.extra_cycles_granted)
	}

	/// Record one `not_yet` verdict idempotently by [`LogicalJudgmentKey`].
	pub fn record_not_yet(
		&mut self,
		key: &LogicalJudgmentKey,
		progress: ProgressEvidenceFingerprint,
	) -> Result<NotYetOutcome> {
		if key.goal_revision != self.goal_revision {
			return Err(Error::Invalid(format!(
				"Cannot charge not_yet for goal_revision {} against budget at {}",
				key.goal_revision.get(),
				self.goal_revision.get()
			)));
		}
		if !self.counted_keys.insert(key.canonical_digest()) {
			return Ok(NotYetOutcome::DuplicateIgnored);
		}
		self.total = self.total.saturating_add(1);
		if self.mode == BudgetMode::Standalone {
			self.stalled = match &self.last_progress {
				Some(prev) if prev == &progress => self.stalled.saturating_add(1),
				_ => 1,
			};
			self.last_progress = Some(progress);
		}
		if self.total >= self.effective_max_total() {
			return Ok(NotYetOutcome::Exhausted {
				reason: NotYetExhaustion::Total,
			});
		}
		if self.mode == BudgetMode::Standalone && self.stalled >= self.limits.max_stalled {
			return Ok(NotYetOutcome::Exhausted {
				reason: NotYetExhaustion::Stalled,
			});
		}
		Ok(NotYetOutcome::Continue {
			stalled: self.stalled,
			total: self.total,
		})
	}

	/// Reset `stalled` on the same `goal_revision` and grant at most one extra
	/// cycle per distinct `human_request_id` after `total` has been reached.
	/// Returns `false` if the answer was already consumed.
	pub(super) fn answered(&self, id: HumanRequestId) -> bool {
		self.consumed_human_answers.contains(&id)
	}

	pub fn resume_after_human_answer(&mut self, human_request_id: HumanRequestId) -> bool {
		if !self.consumed_human_answers.insert(human_request_id) {
			return false;
		}
		if self.mode == BudgetMode::Standalone {
			self.stalled = 0;
		}
		if self.total >= self.effective_max_total() {
			self.extra_cycles_granted = self.extra_cycles_granted.saturating_add(1);
		}
		true
	}

	/// Reset both counters when `goal_revision` strictly advances. Calling with
	/// the current revision is an idempotent no-op returning `Ok(false)`.
	pub fn advance_goal_revision(&mut self, new_revision: GoalRevision) -> Result<bool> {
		if new_revision < self.goal_revision {
			return Err(Error::Invalid(format!(
				"Goal revision cannot move backwards from {} to {}",
				self.goal_revision.get(),
				new_revision.get()
			)));
		}
		if new_revision == self.goal_revision {
			return Ok(false);
		}
		self.goal_revision = new_revision;
		self.stalled = 0;
		self.total = 0;
		self.extra_cycles_granted = 0;
		self.last_progress = None;
		self.counted_keys.clear();
		self.consumed_human_answers.clear();
		Ok(true)
	}
}

/// Stable host-assigned identity for a lineage of work across plans, splits, and merges (ADR 0213).
#[derive(
	Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(transparent)]
pub struct WorkLineageId(pub Uuid);

/// Classification of a handoff operation determining whether it consumes retry budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum HandoffReRequestKind {
	BusinessReRequest,
	QuestionReply,
	InternalStartup,
	Resend,
	InfraRecovery,
}

impl HandoffReRequestKind {
	pub const fn consumes_budget(self) -> bool {
		matches!(self, Self::BusinessReRequest)
	}
}

/// Result of charging a handoff re-request against [`HandoffRetryBudget`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum HandoffOutcome {
	Allowed {
		lineage: WorkLineageId,
		remaining: u8,
	},
	ExhaustedRequireHumanRequest {
		lineage: WorkLineageId,
		limit: u8,
	},
}

/// Work-following handoff retry budget enforcing all five ADR 0213 rules (#1509).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandoffRetryBudget {
	limit: u8,
	remaining: BTreeMap<WorkLineageId, u8>,
	predecessors: BTreeMap<WorkLineageId, Vec<WorkLineageId>>,
	successors: BTreeMap<WorkLineageId, BTreeSet<WorkLineageId>>,
	recorded_operations: BTreeMap<Uuid, (WorkLineageId, HandoffOutcome)>,
}

impl Default for HandoffRetryBudget {
	fn default() -> Self {
		Self::new(DEFAULT_HANDOFF_RETRY_LIMIT)
	}
}

impl HandoffRetryBudget {
	pub fn new(limit: u8) -> Self {
		Self {
			limit,
			remaining: BTreeMap::new(),
			predecessors: BTreeMap::new(),
			successors: BTreeMap::new(),
			recorded_operations: BTreeMap::new(),
		}
	}

	pub const fn limit(&self) -> u8 {
		self.limit
	}

	pub fn remaining(&self, lineage: WorkLineageId) -> Option<u8> {
		self.remaining.get(&lineage).copied()
	}

	pub fn predecessors_of(&self, lineage: WorkLineageId) -> &[WorkLineageId] {
		self.predecessors.get(&lineage).map_or(&[], Vec::as_slice)
	}

	pub fn successors_of(&self, lineage: WorkLineageId) -> Option<&BTreeSet<WorkLineageId>> {
		self.successors.get(&lineage)
	}

	/// Idempotently register a root work lineage with the default allowance.
	/// Re-registering an existing lineage preserves its remaining budget.
	pub fn register_initial(&mut self, lineage: WorkLineageId) -> u8 {
		*self.remaining.entry(lineage).or_insert(self.limit)
	}

	/// Record a handoff operation idempotently by `operation_id`.
	/// Only [`HandoffReRequestKind::BusinessReRequest`] consumes budget.
	pub fn record_re_request(
		&mut self,
		operation_id: Uuid,
		lineage: WorkLineageId,
		kind: HandoffReRequestKind,
	) -> Result<HandoffOutcome> {
		if let Some((recorded_lineage, outcome)) = self.recorded_operations.get(&operation_id) {
			if *recorded_lineage != lineage {
				return Err(Error::Invalid(
					"Operation ID already recorded for a different WorkLineageId".into(),
				));
			}
			return Ok(outcome.clone());
		}
		let Some(&current) = self.remaining.get(&lineage) else {
			return Err(Error::Invalid(
				"Unknown WorkLineageId; inherit from predecessor lineage instead of minting a fresh budget".into(),
			));
		};
		let outcome = if !kind.consumes_budget() {
			HandoffOutcome::Allowed {
				lineage,
				remaining: current,
			}
		} else if current == 0 {
			HandoffOutcome::ExhaustedRequireHumanRequest {
				lineage,
				limit: self.limit,
			}
		} else {
			let next = current - 1;
			self.remaining.insert(lineage, next);
			HandoffOutcome::Allowed {
				lineage,
				remaining: next,
			}
		};
		self.recorded_operations
			.insert(operation_id, (lineage, outcome.clone()));
		Ok(outcome)
	}

	/// Split one parent lineage into one or more child lineages inheriting remaining allowance.
	pub fn split(&mut self, parent: WorkLineageId, children: &[WorkLineageId]) -> Result<u8> {
		if children.is_empty() {
			return Err(Error::Invalid(
				"Split requires at least one child lineage".into(),
			));
		}
		let Some(&parent_remaining) = self.remaining.get(&parent) else {
			return Err(Error::Invalid("Split parent lineage is unknown".into()));
		};
		if children.contains(&parent) {
			return Err(Error::Invalid(
				"Work lineage cannot split into itself".into(),
			));
		}
		for &child in children {
			self.record_edge(parent, child);
			self.remaining
				.entry(child)
				.and_modify(|existing| *existing = (*existing).min(parent_remaining))
				.or_insert(parent_remaining);
		}
		Ok(parent_remaining)
	}

	/// Merge one or more parent lineages into `child`, taking the minimum remaining allowance.
	pub fn merge(&mut self, parents: &[WorkLineageId], child: WorkLineageId) -> Result<u8> {
		self.link_and_inherit_min(parents, child)
	}

	/// Conservatively initialize an unknown lineage by inheriting the minimum
	/// remaining allowance from explicit fallback/parent lineages.
	pub fn inherit_unknown_lineage(
		&mut self,
		child: WorkLineageId,
		fallback_parents: &[WorkLineageId],
	) -> Result<u8> {
		self.link_and_inherit_min(fallback_parents, child)
	}

	fn link_and_inherit_min(
		&mut self,
		parents: &[WorkLineageId],
		child: WorkLineageId,
	) -> Result<u8> {
		if parents.is_empty() {
			return Err(Error::Invalid(
				"Lineage inheritance requires at least one parent lineage".into(),
			));
		}
		if parents.contains(&child) {
			return Err(Error::Invalid(
				"Work lineage cannot inherit from itself".into(),
			));
		}
		let mut inherited: Option<u8> = None;
		for parent in parents {
			let Some(&value) = self.remaining.get(parent) else {
				return Err(Error::Invalid(
					"Cannot inherit handoff budget from an unknown parent lineage".into(),
				));
			};
			inherited = Some(inherited.map_or(value, |min| min.min(value)));
		}
		let inherited = inherited.expect("non-empty parents validated");
		for &parent in parents {
			self.record_edge(parent, child);
		}
		let entry = self
			.remaining
			.entry(child)
			.and_modify(|existing| *existing = (*existing).min(inherited))
			.or_insert(inherited);
		Ok(*entry)
	}

	fn record_edge(&mut self, parent: WorkLineageId, child: WorkLineageId) {
		let preds = self.predecessors.entry(child).or_default();
		if !preds.contains(&parent) {
			preds.push(parent);
		}
		self.successors.entry(parent).or_default().insert(child);
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::goal::{evidence::JudgmentValidityFingerprint, settlement::JudgmentSubject};

	fn key(rev: u64, epoch: i64) -> LogicalJudgmentKey {
		LogicalJudgmentKey {
			subject: JudgmentSubject::StandaloneRun {
				run_id: Uuid::from_u128(10),
			},
			response_epoch: epoch,
			goal_revision: GoalRevision(rev),
			validity: JudgmentValidityFingerprint::parse(format!("v-{rev}-{epoch}")).unwrap(),
		}
	}

	#[test]
	fn standalone_budget_tracks_stalled_total_and_human_answer_idempotency() {
		let mut budget = NotYetBudget::standalone(GoalRevision(1));
		let fp_a = ProgressEvidenceFingerprint::parse("a").unwrap();
		let fp_b = ProgressEvidenceFingerprint::parse("b").unwrap();

		assert_eq!(
			budget.record_not_yet(&key(1, 1), fp_a.clone()).unwrap(),
			NotYetOutcome::Continue {
				stalled: 1,
				total: 1
			}
		);
		assert_eq!(
			budget.record_not_yet(&key(1, 1), fp_a.clone()).unwrap(),
			NotYetOutcome::DuplicateIgnored
		);
		assert_eq!(
			budget.record_not_yet(&key(1, 2), fp_a.clone()).unwrap(),
			NotYetOutcome::Continue {
				stalled: 2,
				total: 2
			}
		);
		assert_eq!(
			budget.record_not_yet(&key(1, 3), fp_b.clone()).unwrap(),
			NotYetOutcome::Continue {
				stalled: 1,
				total: 3
			}
		);
		assert_eq!(
			budget.record_not_yet(&key(1, 4), fp_b.clone()).unwrap(),
			NotYetOutcome::Continue {
				stalled: 2,
				total: 4
			}
		);
		assert_eq!(
			budget.record_not_yet(&key(1, 5), fp_b.clone()).unwrap(),
			NotYetOutcome::Exhausted {
				reason: NotYetExhaustion::Stalled
			}
		);

		let answer_1 = HumanRequestId(Uuid::from_u128(101));
		assert!(budget.resume_after_human_answer(answer_1));
		assert!(!budget.resume_after_human_answer(answer_1));
		assert_eq!(budget.stalled(), 0);
		assert_eq!(budget.effective_max_total(), 6);

		assert_eq!(
			budget.record_not_yet(&key(1, 6), fp_b.clone()).unwrap(),
			NotYetOutcome::Exhausted {
				reason: NotYetExhaustion::Total
			}
		);
		let answer_2 = HumanRequestId(Uuid::from_u128(102));
		assert!(budget.resume_after_human_answer(answer_2));
		assert!(!budget.resume_after_human_answer(answer_2));
		assert_eq!(budget.effective_max_total(), 7);
	}

	#[test]
	fn work_queue_budget_skips_stalled_logic_and_legacy_migration_bounds_total() {
		let mut wq = NotYetBudget::work_queue_item(GoalRevision(1));
		let fp = ProgressEvidenceFingerprint::parse("same").unwrap();
		assert_eq!(
			wq.record_not_yet(&key(1, 1), fp.clone()).unwrap(),
			NotYetOutcome::Continue {
				stalled: 0,
				total: 1
			}
		);
		assert_eq!(
			wq.record_not_yet(&key(1, 2), fp.clone()).unwrap(),
			NotYetOutcome::Continue {
				stalled: 0,
				total: 2
			}
		);
		assert_eq!(
			wq.record_not_yet(&key(1, 3), fp).unwrap(),
			NotYetOutcome::Exhausted {
				reason: NotYetExhaustion::Total
			}
		);

		let legacy = JudgingProgress {
			pending: None,
			consecutive_not_yet: 4,
			budget: None,
			pending_goal_request: None,
			last: None,
		};
		let migrated = NotYetBudget::from_legacy_progress(&legacy, GoalRevision(2));
		assert_eq!(migrated.total(), 4);
		assert_eq!(migrated.stalled(), 0);
	}

	#[test]
	fn handoff_retry_budget_enforces_adr_0213_split_merge_and_unknown_lineage() {
		let mut budget = HandoffRetryBudget::default();
		let root = WorkLineageId(Uuid::from_u128(1));
		let sibling = WorkLineageId(Uuid::from_u128(2));
		let child_a = WorkLineageId(Uuid::from_u128(3));
		let child_b = WorkLineageId(Uuid::from_u128(4));
		let merged = WorkLineageId(Uuid::from_u128(5));
		let unknown = WorkLineageId(Uuid::from_u128(6));

		assert_eq!(budget.register_initial(root), 3);
		assert_eq!(budget.register_initial(sibling), 3);

		assert_eq!(
			budget
				.record_re_request(
					Uuid::from_u128(10),
					root,
					HandoffReRequestKind::InternalStartup
				)
				.unwrap(),
			HandoffOutcome::Allowed {
				lineage: root,
				remaining: 3
			}
		);
		assert_eq!(
			budget
				.record_re_request(
					Uuid::from_u128(11),
					root,
					HandoffReRequestKind::BusinessReRequest
				)
				.unwrap(),
			HandoffOutcome::Allowed {
				lineage: root,
				remaining: 2
			}
		);
		// Replaying the same operation_id does not double-charge.
		assert_eq!(
			budget
				.record_re_request(
					Uuid::from_u128(11),
					root,
					HandoffReRequestKind::BusinessReRequest
				)
				.unwrap(),
			HandoffOutcome::Allowed {
				lineage: root,
				remaining: 2
			}
		);

		assert_eq!(budget.split(root, &[child_a, child_b]).unwrap(), 2);
		assert_eq!(budget.remaining(child_a), Some(2));
		assert_eq!(budget.remaining(child_b), Some(2));
		assert_eq!(budget.merge(&[child_a, sibling], merged).unwrap(), 2);
		assert_eq!(
			budget
				.inherit_unknown_lineage(unknown, &[child_b, sibling])
				.unwrap(),
			2
		);
		assert_eq!(
			budget
				.record_re_request(
					Uuid::from_u128(12),
					child_a,
					HandoffReRequestKind::BusinessReRequest
				)
				.unwrap(),
			HandoffOutcome::Allowed {
				lineage: child_a,
				remaining: 1
			}
		);
		assert_eq!(
			budget
				.record_re_request(
					Uuid::from_u128(13),
					child_a,
					HandoffReRequestKind::BusinessReRequest
				)
				.unwrap(),
			HandoffOutcome::Allowed {
				lineage: child_a,
				remaining: 0
			}
		);
		assert_eq!(
			budget
				.record_re_request(
					Uuid::from_u128(14),
					child_a,
					HandoffReRequestKind::BusinessReRequest
				)
				.unwrap(),
			HandoffOutcome::ExhaustedRequireHumanRequest {
				lineage: child_a,
				limit: 3
			}
		);
	}
}
