//! Canonical domain core for Task Settlement, nested Boundary Failures,
//! generation-time Deliverable lineage, deadlock-free Pilot Gate admission,
//! and viewer-scoped status rollups (ADR 0253, #2075).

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
	DeliverableKind, LineageGraph, ProducedDeliverable, TaintDispute, TaintEvaluation, TaintEvent,
	TaintId, TaintRecord, TaintTarget, TaintTrigger, TaintWaiver, WaiverOperation,
};
pub use pilot::{
	ActiveGateInput, AttemptEnd, CheckFinding, ConsumerReceipt, DispatchRole, GateOperator,
	GateOperatorKind, GateRefusal, PilotBinding, PilotCheck, PilotClearance, PilotClearanceBasis,
	PilotDelivery, PilotEndpoints, PilotExit, PilotGate, PilotGateConfig, PilotGateEvent,
	PilotGateInput, PilotInterventionReason, PilotRoute, PilotVerificationOutcome,
	QueueAdmissionDecision, QueueAdmissionInput, QueueConditions, QueueId, UnverifiableReason,
	UnverifiableWindow, VerificationAuthority, evaluate_queue_admission,
};
pub use record::{
	AbandonedChildRecord, AdoptedVerdictRef, AttemptId, AuthorizedResume, CancelReason,
	EvidenceFingerprint, ExternalEffectAcknowledgement, GoalChange, LiveResumeCheck,
	NonEmptyReason, PreStartDisposition, PreStartTarget, QueueItemDisposition, ResumeDenied,
	RunDisposition, SettlementId, SettlementOutcome, SettlementRecord, Sha256Digest,
	TerminalTargetState, TerminalTransition, UnrecordedCallRecord,
};
pub use reporting::{
	CurrentWorkState, ScopedWorkProjection, ViewerProjectionScope, WorkItemRollupInput,
	WorkRollupSnapshot, build_rollup,
};
