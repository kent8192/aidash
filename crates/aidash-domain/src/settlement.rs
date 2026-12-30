//! Canonical domain core for Task Settlement, nested Boundary Failures,
//! generation-time Deliverable lineage, deadlock-free Pilot Gate admission,
//! and viewer-scoped status rollups (ADR 0253, #2075).

pub mod disposition;
pub mod failure;
pub mod lineage;
pub mod pilot;
pub mod record;
pub mod reporting;

#[cfg(test)]
mod tests;

pub use disposition::AttemptEvidence;
pub use failure::{
	ApplicationFailureCode, BoundaryFailure, BudgetFailureCode, ContextFailureCode,
	DatabaseFailureCode, DriveFailureCode, FailureDisclosure, FoldFailureCode, ForbiddenReason,
	GoalJudgeFailureCode, IdentityServiceFailureCode, PlacementFailureCode, ProtocolBoundary,
	ProviderFailureCode, PublicFailure, RedactedCode, RetryClass, RunnerFailureCode,
	ToolFailureCode,
};
pub use lineage::{
	ConfirmedResult, ConsumedInput, ConsumptionSource, CorrectiveLink, DeliverableBinding,
	DeliverableId, DeliverableKind, LineageGraph, ProducedDeliverable, SettledDeliverableRef,
	TaintDispute, TaintEvaluation, TaintEvent, TaintId, TaintRecord, TaintTarget, TaintTrigger,
	TaintWaiver, WaiverOperation, WorkInputs,
};
pub use pilot::{
	AttemptEnd, CheckFinding, ConsumerReceipt, DispatchRole, GateOperator, GateOperatorKind,
	GateRefusal, PilotBinding, PilotCheck, PilotClearance, PilotClearanceBasis, PilotDelivery,
	PilotEndpoints, PilotExit, PilotGate, PilotGateConfig, PilotGateEvent, PilotGateInput,
	PilotGateStatus, PilotGateView, PilotInterventionReason, PilotRoute, PilotVerificationOutcome,
	ProofSource, QueueAdmissionDecision, QueueConditions, QueueId, ReadPlaces, SampleProgress,
	SpaceBaseRead, UnverifiableReason, UnverifiableWindow, VerificationAuthority,
};
pub use record::{
	AbandonedChildRecord, AdoptedVerdictRef, AttemptId, AuthorizedResume, CancelReason,
	EvidenceFingerprint, ExternalEffectAcknowledgement, GoalChange, LiveResumeCheck,
	NonEmptyReason, PreStartDisposition, PreStartTermination, QueueItemDisposition, ResumeDenied,
	RunDisposition, SettlementId, SettlementOutcome, SettlementRecord, Sha256Digest,
	TerminalTargetState, TerminalTransition, UnrecordedCallRecord, UnstartedItemDisposition,
	acknowledged_calls,
};
pub use reporting::{
	CurrentWorkState, DeliverableCounts, EndedCardHistory, FailedWorkSummary, JudgmentRef,
	KanbanColumnCounts, QueueOutcomeCounts, ReportSnapshot, ScopedWorkProjection,
	SettledDisposition, SettledOutcomeCounts, SettlementFacts, StopReason, StoppedCardSummary,
	ViewerProjectionScope, WorkItemRollupInput, WorkRollupSnapshot, build_rollup,
	current_state_from_queue_item, current_state_from_task_and_settlement,
	current_state_of_running_item, is_failed_settlement, settlement_failure,
	settlement_failure_public_code, summarize_queue_items,
};
