//! Canonical domain core for Task Settlement, nested Boundary Failures,
//! generation-time Deliverable lineage, deadlock-free Pilot Gate admission,
//! and viewer-scoped status rollups (ADR 0238, #2075).

pub mod failure;
pub mod lineage;
pub mod pilot;
pub mod record;
pub mod reporting;

#[cfg(test)]
mod tests;

pub use failure::{
	BoundaryFailure, BudgetFailureCode, ContextFailureCode, DatabaseFailureCode, DriveFailureCode,
	FailureDisclosure, FoldFailureCode, ForbiddenReason, GoalJudgeFailureCode,
	PlacementFailureCode, ProtocolBoundary, ProviderFailureCode, RedactedCode, RetryClass,
	RunnerFailureCode, ToolFailureCode,
};
pub use lineage::{
	ConfirmedResult, ConsumedInput, ConsumptionSource, DeliverableBinding, DeliverableId,
	DeliverableKind, LineageGraph, ProducedDeliverable, SettledDeliverableRef, TaintDispute,
	TaintEvaluation, TaintEvent, TaintId, TaintRecord, TaintTarget, TaintTrigger, TaintWaiver,
	WaiverOperation,
};
pub use pilot::{
	ConsumerReceipt, DispatchRole, PilotClearance, PilotGateConfig, PilotInterventionReason,
	PilotVerificationOutcome, QueueAdmissionDecision, QueueAdmissionInput, UnverifiableReason,
	VerificationAuthority, evaluate_queue_admission,
};
pub use record::{
	AbandonedChildRecord, AttemptId, AuthorizedResume, CancelReason, ExternalEffectAcknowledgement,
	GoalChange, LiveResumeCheck, NonEmptyReason, PreStartDisposition, PreStartTarget,
	QueueItemDisposition, ResumeDenied, RunDisposition, SettlementId, SettlementOutcome,
	SettlementRecord, Sha256Digest, TerminalTargetState, TerminalTransition, UnrecordedCallRecord,
};
pub use reporting::{
	CurrentWorkState, ScopedWorkProjection, ViewerProjectionScope, WorkItemRollupInput,
	WorkRollupSnapshot, build_rollup,
};
