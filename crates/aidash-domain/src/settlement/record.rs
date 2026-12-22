//! Immutable Task Settlement records, subject-coupled dispositions, and
//! live resume-time authorization tokens (ADR 0253, #1621, #1952).

use super::{
	failure::{BoundaryFailure, RetryClass},
	lineage::ProducedDeliverable,
};
use crate::{
	Error, Result,
	entities::{RunPhase, TaskStatus},
	topology::work_queue::QueueItemStatus,
};
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use uuid::Uuid;

const MAX_REASON_CHARS: usize = 2_000;

/// Independent immutable attempt identifier (never a resettable counter).
#[derive(
	Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(transparent)]
pub struct AttemptId(Uuid);

impl AttemptId {
	pub fn new() -> Self {
		Self(Uuid::now_v7())
	}

	pub fn from_uuid(id: Uuid) -> Self {
		Self(id)
	}

	pub fn as_uuid(self) -> Uuid {
		self.0
	}
}

impl Default for AttemptId {
	fn default() -> Self {
		Self::new()
	}
}

/// Immutable identifier for a committed Task Settlement record.
#[derive(
	Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(transparent)]
pub struct SettlementId(Uuid);

impl SettlementId {
	pub fn new() -> Self {
		Self(Uuid::now_v7())
	}

	pub fn from_uuid(id: Uuid) -> Self {
		Self(id)
	}

	pub fn as_uuid(self) -> Uuid {
		self.0
	}
}

impl Default for SettlementId {
	fn default() -> Self {
		Self::new()
	}
}

/// Validated lowercase 64-character hex SHA-256 content digest.
///
/// ```compile_fail
/// use aidash_domain::settlement::Sha256Digest;
/// let _ = Sha256Digest("not-a-digest".to_string());
/// ```
#[derive(
	Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(try_from = "String", into = "String")]
pub struct Sha256Digest(String);

impl Sha256Digest {
	pub fn parse(raw: &str) -> Result<Self> {
		let trimmed = raw.trim();
		if trimmed.len() != 64
			|| !trimmed
				.bytes()
				.all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
		{
			return Err(Error::Invalid(
				"SHA-256 digest must be 64 lowercase hexadecimal characters".into(),
			));
		}
		Ok(Self(trimmed.to_owned()))
	}

	pub fn as_str(&self) -> &str {
		&self.0
	}
}

impl TryFrom<String> for Sha256Digest {
	type Error = Error;

	fn try_from(value: String) -> Result<Self> {
		Self::parse(&value)
	}
}

impl From<Sha256Digest> for String {
	fn from(value: Sha256Digest) -> Self {
		value.0
	}
}

/// Validated non-empty bounded reason string (1–2,000 characters).
///
/// ```compile_fail
/// use aidash_domain::settlement::NonEmptyReason;
/// let _ = NonEmptyReason(String::new());
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "String", into = "String")]
pub struct NonEmptyReason(String);

impl NonEmptyReason {
	pub fn parse(raw: impl Into<String>) -> Result<Self> {
		let value = raw.into();
		let trimmed = value.trim();
		if trimmed.is_empty() || trimmed.chars().count() > MAX_REASON_CHARS {
			return Err(Error::Invalid(
				"Reason must contain 1–2,000 non-whitespace characters".into(),
			));
		}
		Ok(Self(trimmed.to_owned()))
	}

	pub fn as_str(&self) -> &str {
		&self.0
	}
}

impl TryFrom<String> for NonEmptyReason {
	type Error = Error;

	fn try_from(value: String) -> Result<Self> {
		Self::parse(value)
	}
}

impl From<NonEmptyReason> for String {
	fn from(value: NonEmptyReason) -> Self {
		value.0
	}
}

/// Digest of everything a Goal verdict was judged against: the Goal revision,
/// the attempt, the evidence set and the submitted content. A separate type
/// keeps it apart from the content digest of a Deliverable.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(transparent)]
pub struct EvidenceFingerprint(Sha256Digest);

impl EvidenceFingerprint {
	pub fn new(digest: Sha256Digest) -> Self {
		Self(digest)
	}

	pub fn as_digest(&self) -> &Sha256Digest {
		&self.0
	}
}

/// Reference to the Goal verdict that was *adopted* for one attempt and one
/// Goal revision. A recorded verdict that nobody adopted yet has no such
/// reference, and the settlement transaction checks the adoption again.
///
/// A Message ID, or any other bare UUID, is not a verdict reference:
///
/// ```compile_fail
/// use aidash_domain::settlement::RunDisposition;
/// let completion_message_id = uuid::Uuid::nil();
/// let _ = RunDisposition::GoalImpossible { verdict_ref: completion_message_id };
/// ```
///
/// ```compile_fail
/// use aidash_domain::settlement::QueueItemDisposition;
/// let completion_message_id = uuid::Uuid::nil();
/// let _ = QueueItemDisposition::Completed { verdict_ref: Some(completion_message_id) };
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "AdoptedVerdictRefWire")]
pub struct AdoptedVerdictRef {
	verdict_id: Uuid,
	attempt_id: AttemptId,
	goal_revision: u64,
	evidence_fingerprint: EvidenceFingerprint,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct AdoptedVerdictRefWire {
	verdict_id: Uuid,
	attempt_id: AttemptId,
	goal_revision: u64,
	evidence_fingerprint: EvidenceFingerprint,
}

impl TryFrom<AdoptedVerdictRefWire> for AdoptedVerdictRef {
	type Error = Error;

	fn try_from(wire: AdoptedVerdictRefWire) -> Result<Self> {
		Self::new(
			wire.verdict_id,
			wire.attempt_id,
			wire.goal_revision,
			wire.evidence_fingerprint,
		)
	}
}

impl AdoptedVerdictRef {
	pub fn new(
		verdict_id: Uuid,
		attempt_id: AttemptId,
		goal_revision: u64,
		evidence_fingerprint: EvidenceFingerprint,
	) -> Result<Self> {
		if verdict_id.is_nil() {
			return Err(Error::Invalid(
				"Adopted verdict reference requires a verdict ID".into(),
			));
		}
		Ok(Self {
			verdict_id,
			attempt_id,
			goal_revision,
			evidence_fingerprint,
		})
	}

	pub fn verdict_id(&self) -> Uuid {
		self.verdict_id
	}

	pub fn attempt_id(&self) -> AttemptId {
		self.attempt_id
	}

	pub fn goal_revision(&self) -> u64 {
		self.goal_revision
	}

	pub fn evidence_fingerprint(&self) -> &EvidenceFingerprint {
		&self.evidence_fingerprint
	}
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CancelReason {
	RequesterCancelled,
	ConductorStopped { reason: NonEmptyReason },
	ParentEnded,
	TenantDeleted,
	AuthorityRevoked,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PreStartTarget {
	Task { task_id: Uuid },
	QueueItem { queue: String, item_id: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "disposition", rename_all = "snake_case")]
pub enum RunDisposition {
	Completed {
		verdict_ref: Option<AdoptedVerdictRef>,
	},
	CouldNot {
		reason: NonEmptyReason,
	},
	GoalImpossible {
		verdict_ref: AdoptedVerdictRef,
	},
	BudgetStop,
	Cancelled {
		reason: CancelReason,
	},
	OrphanedWork {
		reason: NonEmptyReason,
	},
	Failed {
		failure: BoundaryFailure,
	},
}

impl RunDisposition {
	/// The adopted verdict this disposition rests on, when a judge decided it.
	pub fn verdict_ref(&self) -> Option<&AdoptedVerdictRef> {
		match self {
			Self::Completed { verdict_ref } => verdict_ref.as_ref(),
			Self::GoalImpossible { verdict_ref } => Some(verdict_ref),
			_ => None,
		}
	}

	pub fn retry_class(&self) -> RetryClass {
		match self {
			Self::Completed { .. } | Self::Cancelled { .. } => RetryClass::Never,
			Self::CouldNot { .. } | Self::GoalImpossible { .. } | Self::OrphanedWork { .. } => {
				RetryClass::RequiresGoalOrPlanChange
			}
			Self::BudgetStop => RetryClass::RequiresHuman,
			Self::Failed { failure } => failure.retry_class(),
		}
	}
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "disposition", rename_all = "snake_case")]
pub enum QueueItemDisposition {
	Completed {
		verdict_ref: Option<AdoptedVerdictRef>,
	},
	CouldNot {
		reason: NonEmptyReason,
	},
	GoalImpossible {
		verdict_ref: AdoptedVerdictRef,
	},
	Cancelled {
		reason: CancelReason,
	},
	Failed {
		failure: BoundaryFailure,
	},
}

impl QueueItemDisposition {
	/// The adopted verdict this disposition rests on, when a judge decided it.
	pub fn verdict_ref(&self) -> Option<&AdoptedVerdictRef> {
		match self {
			Self::Completed { verdict_ref } => verdict_ref.as_ref(),
			Self::GoalImpossible { verdict_ref } => Some(verdict_ref),
			_ => None,
		}
	}

	pub fn retry_class(&self) -> RetryClass {
		match self {
			Self::Completed { .. } | Self::Cancelled { .. } => RetryClass::Never,
			Self::CouldNot { .. } | Self::GoalImpossible { .. } => {
				RetryClass::RequiresGoalOrPlanChange
			}
			Self::Failed { failure } => failure.retry_class(),
		}
	}
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "disposition", rename_all = "snake_case")]
pub enum PreStartDisposition {
	Failed { failure: BoundaryFailure },
	Cancelled { reason: CancelReason },
	Abandoned { reason: NonEmptyReason },
}

impl PreStartDisposition {
	pub fn retry_class(&self) -> RetryClass {
		match self {
			Self::Cancelled { .. } | Self::Abandoned { .. } => RetryClass::Never,
			Self::Failed { failure } => failure.retry_class(),
		}
	}
}

/// Subject-coupled terminal outcome.
///
/// Pairing a pre-start termination with a run-only disposition such as
/// `BudgetStop` fails to compile:
///
/// ```compile_fail
/// use aidash_domain::settlement::{
///     PreStartDisposition, PreStartTarget, RunDisposition, SettlementOutcome,
/// };
/// use uuid::Uuid;
///
/// let _ = SettlementOutcome::PreStartTermination {
///     target: PreStartTarget::Task { task_id: Uuid::nil() },
///     disposition: RunDisposition::BudgetStop,
/// };
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "subject", rename_all = "snake_case")]
pub enum SettlementOutcome {
	RunAttempt {
		task_id: Uuid,
		run_id: Uuid,
		attempt_id: AttemptId,
		disposition: RunDisposition,
	},
	QueueItemAttempt {
		queue: String,
		item_id: String,
		attempt_id: AttemptId,
		disposition: QueueItemDisposition,
	},
	PreStartTermination {
		target: PreStartTarget,
		disposition: PreStartDisposition,
	},
}

impl SettlementOutcome {
	pub fn retry_class(&self) -> RetryClass {
		match self {
			Self::RunAttempt { disposition, .. } => disposition.retry_class(),
			Self::QueueItemAttempt { disposition, .. } => disposition.retry_class(),
			Self::PreStartTermination { disposition, .. } => disposition.retry_class(),
		}
	}

	pub fn is_completed(&self) -> bool {
		matches!(
			self,
			Self::RunAttempt {
				disposition: RunDisposition::Completed { .. },
				..
			} | Self::QueueItemAttempt {
				disposition: QueueItemDisposition::Completed { .. },
				..
			}
		)
	}

	pub fn verdict_ref(&self) -> Option<&AdoptedVerdictRef> {
		match self {
			Self::RunAttempt { disposition, .. } => disposition.verdict_ref(),
			Self::QueueItemAttempt { disposition, .. } => disposition.verdict_ref(),
			Self::PreStartTermination { .. } => None,
		}
	}

	pub fn attempt_id(&self) -> Option<AttemptId> {
		match self {
			Self::RunAttempt { attempt_id, .. } | Self::QueueItemAttempt { attempt_id, .. } => {
				Some(*attempt_id)
			}
			Self::PreStartTermination { .. } => None,
		}
	}
}

/// Immutable record of an Unrecorded Call recovered before settlement commits (#1195, !1915).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UnrecordedCallRecord {
	pub invocation_id: Uuid,
	pub tool: String,
	pub moved_on: bool,
}

/// Separate append-only human acknowledgement of an [`UnrecordedCallRecord`]
/// (preserving `CONTEXT.md` immutability of Unrecorded Calls).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ExternalEffectAcknowledgement {
	pub invocation_id: Uuid,
	pub acknowledged_by: String,
	pub acknowledged_at: DateTime<Utc>,
	pub note: NonEmptyReason,
}

/// Home-reconciled child Task abandoned during or before parent settlement (#1952).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AbandonedChildRecord {
	pub task_id: Uuid,
	pub title: String,
	pub early_abandonment: bool,
}

/// Immutable terminal settlement record.
///
/// Fields are private so callers must validate invariants via
/// [`SettlementRecord::new`]. Deserialization runs the same constructor, so a
/// stored row or a peer payload cannot carry an invalid record either:
///
/// ```compile_fail
/// use aidash_domain::settlement::SettlementRecord;
/// let _ = SettlementRecord { id: todo!(), ..todo!() };
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "SettlementRecordWire")]
pub struct SettlementRecord {
	id: SettlementId,
	outcome: SettlementOutcome,
	produced_deliverables: Vec<ProducedDeliverable>,
	abandoned_children: Vec<AbandonedChildRecord>,
	unrecorded_calls: Vec<UnrecordedCallRecord>,
	#[serde(skip_serializing_if = "Option::is_none")]
	completion_message_id: Option<Uuid>,
	settled_at: DateTime<Utc>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SettlementRecordWire {
	id: SettlementId,
	outcome: SettlementOutcome,
	produced_deliverables: Vec<ProducedDeliverable>,
	abandoned_children: Vec<AbandonedChildRecord>,
	unrecorded_calls: Vec<UnrecordedCallRecord>,
	#[serde(default)]
	completion_message_id: Option<Uuid>,
	settled_at: DateTime<Utc>,
}

impl TryFrom<SettlementRecordWire> for SettlementRecord {
	type Error = Error;

	fn try_from(wire: SettlementRecordWire) -> Result<Self> {
		Self::new(
			wire.id,
			wire.outcome,
			wire.produced_deliverables,
			wire.abandoned_children,
			wire.unrecorded_calls,
			wire.completion_message_id,
			wire.settled_at,
		)
	}
}

impl SettlementRecord {
	#[allow(clippy::too_many_arguments)]
	pub fn new(
		id: SettlementId,
		outcome: SettlementOutcome,
		produced_deliverables: Vec<ProducedDeliverable>,
		abandoned_children: Vec<AbandonedChildRecord>,
		unrecorded_calls: Vec<UnrecordedCallRecord>,
		completion_message_id: Option<Uuid>,
		settled_at: DateTime<Utc>,
	) -> Result<Self> {
		if matches!(outcome, SettlementOutcome::PreStartTermination { .. }) {
			if !produced_deliverables.is_empty() {
				return Err(Error::Invalid(
					"Pre-start termination cannot record produced deliverables".into(),
				));
			}
			if !unrecorded_calls.is_empty() {
				return Err(Error::Invalid(
					"Pre-start termination cannot record unrecorded external calls".into(),
				));
			}
		}
		let expected_attempt = outcome.attempt_id();
		if let Some(verdict) = outcome.verdict_ref()
			&& Some(verdict.attempt_id()) != expected_attempt
		{
			return Err(Error::Invalid(
				"Adopted verdict must belong to the settled attempt".into(),
			));
		}
		let mut seen_deliverables = BTreeSet::new();
		for deliverable in &produced_deliverables {
			if Some(deliverable.producer_attempt()) != expected_attempt {
				return Err(Error::Invalid(
					"Produced deliverable attempt ID must match the settled attempt".into(),
				));
			}
			if !seen_deliverables.insert(deliverable.id()) {
				return Err(Error::Invalid(
					"Produced deliverables must have unique DeliverableIds".into(),
				));
			}
		}
		let mut seen_abandoned = BTreeSet::new();
		for child in &abandoned_children {
			if !seen_abandoned.insert(child.task_id) {
				return Err(Error::Invalid(
					"Abandoned children must have unique task IDs".into(),
				));
			}
		}
		let mut seen_invocations = BTreeSet::new();
		for call in &unrecorded_calls {
			if call.tool.trim().is_empty() {
				return Err(Error::Invalid(
					"Unrecorded call tool name must not be empty".into(),
				));
			}
			if !seen_invocations.insert(call.invocation_id) {
				return Err(Error::Invalid(
					"Unrecorded calls must have unique invocation IDs".into(),
				));
			}
		}
		Ok(Self {
			id,
			outcome,
			produced_deliverables,
			abandoned_children,
			unrecorded_calls,
			completion_message_id,
			settled_at,
		})
	}

	pub fn id(&self) -> SettlementId {
		self.id
	}

	pub fn outcome(&self) -> &SettlementOutcome {
		&self.outcome
	}

	pub fn produced_deliverables(&self) -> &[ProducedDeliverable] {
		&self.produced_deliverables
	}

	pub fn abandoned_children(&self) -> &[AbandonedChildRecord] {
		&self.abandoned_children
	}

	pub fn unrecorded_calls(&self) -> &[UnrecordedCallRecord] {
		&self.unrecorded_calls
	}

	pub fn completion_message_id(&self) -> Option<Uuid> {
		self.completion_message_id
	}

	pub fn settled_at(&self) -> DateTime<Utc> {
		self.settled_at
	}

	/// Effective failure-time retry class after checking whether every
	/// [`UnrecordedCallRecord`] has an explicit [`ExternalEffectAcknowledgement`].
	pub fn effective_retry_class(
		&self,
		acknowledgements: &[ExternalEffectAcknowledgement],
	) -> RetryClass {
		let base = self.outcome.retry_class();
		if base == RetryClass::Never {
			return RetryClass::Never;
		}
		if self.has_unacknowledged_calls(acknowledgements) {
			return RetryClass::RequiresHuman;
		}
		base
	}

	pub fn has_unacknowledged_calls(
		&self,
		acknowledgements: &[ExternalEffectAcknowledgement],
	) -> bool {
		let acked: BTreeSet<Uuid> = acknowledgements
			.iter()
			.map(|ack| ack.invocation_id)
			.collect();
		self.unrecorded_calls
			.iter()
			.any(|call| !acked.contains(&call.invocation_id))
	}
}

/// Terminal state derived from a [`SettlementOutcome`] inside a single
/// [`TerminalTransition`] value (ADR 0253 Section 5.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TerminalTargetState {
	RunAndTask {
		run_phase: RunPhase,
		task_status: TaskStatus,
	},
	TaskOnly {
		task_status: TaskStatus,
	},
	QueueItem {
		status: QueueItemStatus,
	},
}

/// Single combined terminal transition value carrying both the derived
/// terminal state and its immutable [`SettlementRecord`] payload so PR 2 can
/// embed it into `RunSlot FSM`, Card Writer, and the single terminal
/// persistence port (ADR 0253 Section 5.1).
///
/// Fields are private so a terminal state cannot be constructed without a
/// matching [`SettlementRecord`]:
///
/// ```compile_fail
/// use aidash_domain::settlement::TerminalTransition;
/// let _ = TerminalTransition { next_state: todo!(), settlement: todo!() };
/// ```
///
/// It is not a wire type. Reading one back could pair a record with a state it
/// does not lead to, so only the record is read and the state derived again:
///
/// ```compile_fail
/// use aidash_domain::settlement::TerminalTransition;
/// fn wire<T: serde::de::DeserializeOwned>() {}
/// wire::<TerminalTransition>();
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct TerminalTransition {
	next_state: TerminalTargetState,
	settlement: SettlementRecord,
}

impl TerminalTransition {
	/// Derive the matching terminal state from `settlement` and bind both into
	/// one combined transition value.
	pub fn from_settlement(settlement: SettlementRecord) -> Result<Self> {
		let next_state = match settlement.outcome() {
			SettlementOutcome::RunAttempt { disposition, .. } => {
				let (run_phase, task_status) = match disposition {
					RunDisposition::Completed { .. } => {
						(RunPhase::Completed, TaskStatus::Completed)
					}
					RunDisposition::Cancelled { .. } => {
						(RunPhase::Cancelled, TaskStatus::Cancelled)
					}
					RunDisposition::CouldNot { .. }
					| RunDisposition::GoalImpossible { .. }
					| RunDisposition::BudgetStop
					| RunDisposition::OrphanedWork { .. }
					| RunDisposition::Failed { .. } => (RunPhase::Failed, TaskStatus::Failed),
				};
				TerminalTargetState::RunAndTask {
					run_phase,
					task_status,
				}
			}
			SettlementOutcome::QueueItemAttempt { disposition, .. } => {
				let status = match disposition {
					QueueItemDisposition::Completed { .. } => QueueItemStatus::Completed,
					QueueItemDisposition::Cancelled { .. } => QueueItemStatus::Cancelled,
					QueueItemDisposition::Failed {
						failure: BoundaryFailure::Fold(super::failure::FoldFailureCode::Conflict),
					} => QueueItemStatus::FoldConflict,
					QueueItemDisposition::CouldNot { .. }
					| QueueItemDisposition::GoalImpossible { .. }
					| QueueItemDisposition::Failed { .. } => QueueItemStatus::Failed,
				};
				TerminalTargetState::QueueItem { status }
			}
			SettlementOutcome::PreStartTermination {
				target: PreStartTarget::Task { .. },
				disposition,
			} => {
				let task_status = match disposition {
					PreStartDisposition::Failed { .. } => TaskStatus::Failed,
					PreStartDisposition::Cancelled { .. } => TaskStatus::Cancelled,
					PreStartDisposition::Abandoned { .. } => TaskStatus::Abandoned,
				};
				TerminalTargetState::TaskOnly { task_status }
			}
			SettlementOutcome::PreStartTermination {
				target: PreStartTarget::QueueItem { .. },
				disposition,
			} => {
				let status = match disposition {
					PreStartDisposition::Failed {
						failure: BoundaryFailure::Fold(super::failure::FoldFailureCode::Conflict),
					} => QueueItemStatus::FoldConflict,
					PreStartDisposition::Failed { .. } => QueueItemStatus::Failed,
					PreStartDisposition::Cancelled { .. } => QueueItemStatus::Cancelled,
					PreStartDisposition::Abandoned { .. } => {
						return Err(Error::Invalid(
							"QueueItem pre-start termination does not map to an Abandoned QueueItemStatus"
								.into(),
						));
					}
				};
				TerminalTargetState::QueueItem { status }
			}
		};
		Ok(Self {
			next_state,
			settlement,
		})
	}

	pub fn next_state(&self) -> TerminalTargetState {
		self.next_state
	}

	pub fn settlement(&self) -> &SettlementRecord {
		&self.settlement
	}

	pub fn into_parts(self) -> (TerminalTargetState, SettlementRecord) {
		(self.next_state, self.settlement)
	}
}

/// Goal selection supplied when requesting a Run resume (#1621).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum GoalChange {
	KeepSame { goal: String },
	Rewritten { previous: String, next: String },
}

/// Live resume-time inputs required to construct [`AuthorizedResume`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveResumeCheck<'a> {
	pub requester: String,
	pub tenant: String,
	pub task_id: Uuid,
	pub run_id: Uuid,
	pub expected_task_revision: i64,
	pub expected_run_revision: i64,
	pub operation_id: Uuid,
	pub goal_change: GoalChange,
	pub acknowledgements: &'a [ExternalEffectAcknowledgement],
	/// Durable ADR 0233 pre-dispatch / external-effect safety confirmation.
	pub pre_dispatch_safe: bool,
	pub authority_current: bool,
	pub budget_available: bool,
	pub resources_ready: bool,
	pub has_unresolved_taint: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ResumeDenied {
	#[error("only RunAttempt settlements can be resumed via AuthorizedResume")]
	NotARunAttempt,
	#[error("target task_id or run_id does not match the settled attempt")]
	TargetMismatch,
	#[error("requester or tenant identity is empty")]
	MissingActor,
	#[error("settlement disposition is permanently non-retryable")]
	NeverRetryable,
	#[error("unacknowledged unrecorded external calls block resume")]
	UnacknowledgedExternalCalls,
	#[error("external effect pre-dispatch safety is not confirmed (ADR 0233)")]
	UnsafeExternalDispatchState,
	#[error("failure requires human intervention and cannot resume automatically")]
	RequiresHumanIntervention,
	#[error("failure or unresolved taint requires a rewritten Goal or plan change")]
	RequiresGoalChange,
	#[error("rewritten Goal must differ from the previous Goal and be non-empty")]
	InvalidGoalRewrite,
	#[error("requester authority is no longer current")]
	AuthorityNotCurrent,
	#[error("budget is unavailable for resume")]
	BudgetUnavailable,
	#[error("required execution resources are not ready")]
	ResourcesUnavailable,
}

/// Resume-time proof token binding all authorization, revision, and safety checks (#1621).
///
/// Cannot be constructed directly from unvalidated DTOs:
///
/// ```compile_fail
/// use aidash_domain::settlement::AuthorizedResume;
/// let _ = AuthorizedResume { task_id: uuid::Uuid::nil(), ..todo!() };
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthorizedResume {
	requester: String,
	tenant: String,
	task_id: Uuid,
	run_id: Uuid,
	failed_attempt_id: AttemptId,
	settlement_id: SettlementId,
	expected_task_revision: i64,
	expected_run_revision: i64,
	operation_id: Uuid,
	goal_change: GoalChange,
	reset_task_to_running: bool,
}

impl AuthorizedResume {
	/// Evaluate whether `settlement` may resume *now* under `live`.
	///
	/// Notice that no [`crate::deliverable::CompletionDetails`] or Completion
	/// Message is accepted: technical failures with zero prose messages remain
	/// resumable when all safety checks hold (#1621).
	pub fn evaluate(
		settlement: &SettlementRecord,
		live: LiveResumeCheck<'_>,
	) -> std::result::Result<Self, ResumeDenied> {
		let SettlementOutcome::RunAttempt {
			task_id,
			run_id,
			attempt_id,
			..
		} = settlement.outcome()
		else {
			return Err(ResumeDenied::NotARunAttempt);
		};
		if *task_id != live.task_id || *run_id != live.run_id {
			return Err(ResumeDenied::TargetMismatch);
		}
		if live.requester.trim().is_empty() || live.tenant.trim().is_empty() {
			return Err(ResumeDenied::MissingActor);
		}
		if !live.authority_current {
			return Err(ResumeDenied::AuthorityNotCurrent);
		}
		if !live.budget_available {
			return Err(ResumeDenied::BudgetUnavailable);
		}
		if !live.resources_ready {
			return Err(ResumeDenied::ResourcesUnavailable);
		}
		if settlement.has_unacknowledged_calls(live.acknowledgements) {
			return Err(ResumeDenied::UnacknowledgedExternalCalls);
		}
		if !live.pre_dispatch_safe {
			return Err(ResumeDenied::UnsafeExternalDispatchState);
		}
		let retry_class = settlement.effective_retry_class(live.acknowledgements);
		match retry_class {
			RetryClass::Never => return Err(ResumeDenied::NeverRetryable),
			RetryClass::RequiresHuman => return Err(ResumeDenied::RequiresHumanIntervention),
			RetryClass::RequiresGoalOrPlanChange => {
				if !matches!(live.goal_change, GoalChange::Rewritten { .. }) {
					return Err(ResumeDenied::RequiresGoalChange);
				}
			}
			RetryClass::SameGoalEligible => {
				if live.has_unresolved_taint
					&& !matches!(live.goal_change, GoalChange::Rewritten { .. })
				{
					return Err(ResumeDenied::RequiresGoalChange);
				}
			}
		}
		if let GoalChange::Rewritten { previous, next } = &live.goal_change
			&& (next.trim().is_empty() || next.trim() == previous.trim())
		{
			return Err(ResumeDenied::InvalidGoalRewrite);
		}
		Ok(Self {
			requester: live.requester,
			tenant: live.tenant,
			task_id: *task_id,
			run_id: *run_id,
			failed_attempt_id: *attempt_id,
			settlement_id: settlement.id(),
			expected_task_revision: live.expected_task_revision,
			expected_run_revision: live.expected_run_revision,
			operation_id: live.operation_id,
			goal_change: live.goal_change,
			// Same-Goal and rewritten-Goal resumes both transition Task -> RUNNING atomically.
			reset_task_to_running: true,
		})
	}

	pub fn requester(&self) -> &str {
		&self.requester
	}

	pub fn tenant(&self) -> &str {
		&self.tenant
	}

	pub fn task_id(&self) -> Uuid {
		self.task_id
	}

	pub fn run_id(&self) -> Uuid {
		self.run_id
	}

	pub fn failed_attempt_id(&self) -> AttemptId {
		self.failed_attempt_id
	}

	pub fn settlement_id(&self) -> SettlementId {
		self.settlement_id
	}

	pub fn expected_task_revision(&self) -> i64 {
		self.expected_task_revision
	}

	pub fn expected_run_revision(&self) -> i64 {
		self.expected_run_revision
	}

	pub fn operation_id(&self) -> Uuid {
		self.operation_id
	}

	pub fn goal_change(&self) -> &GoalChange {
		&self.goal_change
	}

	pub fn reset_task_to_running(&self) -> bool {
		self.reset_task_to_running
	}
}
