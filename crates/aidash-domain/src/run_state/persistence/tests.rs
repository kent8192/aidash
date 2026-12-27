use super::*;
use crate::{RawRun, context::Context};
use rstest::{fixture, rstest};
use serde_json::json;
use uuid::Uuid;

#[rstest]
#[case::decider("Decider", false, 6)]
#[case::service("Native memory", true, 0)]
fn outage_tracking_survives_wake_and_is_cleared_after_progress(
	mut run: Run,
	#[case] service: &str,
	#[case] short_retries_exhausted: bool,
	#[case] decider_retry: u32,
) {
	let start = chrono::DateTime::parse_from_rfc3339("2030-01-01T00:00:00Z")
		.unwrap()
		.to_utc();
	run.recovery.outage = Some(crate::run_state::OutageTracking {
		service: service.into(),
		started_at: start,
		short_retries_exhausted,
	});
	run.recovery.decider_retry = decider_retry;
	let resumed = run.worker_snapshot(RunEventKind::OutageResumed).unwrap();
	let (_, recovery) = crate::run_state::decode(run.phase(), resumed.pending).unwrap();
	let outage = recovery.outage.unwrap();
	assert_eq!(outage.service, service);
	assert_eq!(outage.started_at, start);
	assert_eq!(outage.short_retries_exhausted, short_retries_exhausted);
	assert_eq!(recovery.decider_retry, decider_retry);
	assert!(recovery.retry.is_none());
	let completed = run.worker_snapshot(RunEventKind::ModelCompleted).unwrap();
	assert!(completed.pending["recovery"].get("outage").is_none());
	assert!(completed.pending["recovery"].get("decider_retry").is_none());
	assert!(completed.effects.require_fresh_input);
	assert!(completed.effects.accept_sources);
	assert!(!completed.effects.allow_cancelled);
}
#[fixture]
fn run() -> Run {
	serde_json::from_value::<RawRun>(json!({
        "id":Uuid::from_u128(1),"task_id":Uuid::from_u128(2),"thread_id":Uuid::from_u128(3),
        "node":"brave-otter-k3m9q2xa","home_node":"aidash://home/brave-otter-k3m9q2xa","agent_id":"agent","agent_version":"1","phase":"READY","control":"ACTIVE",
        "step":4,"revision":7,"observed_input_seq":9,"ledger_worker_ready":true,
        "causes":{"current_wait":{"kind":"database","detail":"saved diagnostic"},"last_transient_error":"database","terminal_cause":null},
        "lease_owner":Uuid::from_u128(5),"updated_at":"2030-01-01T00:00:00Z",
        "context":Context::default(),"pending":{"state_version":1,"data":{},"recovery":{"retry":{"count":3,"at":"2030-01-01T00:00:00Z"},"lease_recoveries":1}}
    })).unwrap().decode().unwrap()
}
#[rstest]
#[case::retry(RunEventKind::Retrying, true, true)]
#[case::semantic_retry(RunEventKind::SemanticRetrying, true, true)]
#[case::decider_retry(RunEventKind::DeciderRetrying, true, true)]
#[case::node_retry(RunEventKind::NodeRetrying, true, true)]
#[case::failure_delivery(RunEventKind::FailurePending, true, true)]
#[case::settle_waiting(RunEventKind::SettleWaiting, false, true)]
#[case::failed(RunEventKind::Failed, false, false)]
#[case::model_completed(RunEventKind::ModelCompleted, false, false)]
#[case::run_completed(RunEventKind::Completed, false, false)]
#[case::cancelled(RunEventKind::Cancelled, false, false)]
fn worker_save_keeps_only_the_event_specific_retry_and_wait(
	run: Run,
	#[case] event: RunEventKind,
	#[case] keep_retry: bool,
	#[case] keep_wait: bool,
) {
	let before = serde_json::to_value(&run).unwrap();
	let snapshot = run.worker_snapshot(event).unwrap();
	let mut pending = run.stored_pending().unwrap();
	if !keep_retry {
		pending["recovery"]["retry"] = Value::Null;
	}
	// None of these saves retains the lease, so each one ends the step.
	pending["recovery"]
		.as_object_mut()
		.unwrap()
		.remove("lease_recoveries");
	assert_eq!(snapshot.pending, pending);
	assert_eq!(snapshot.causes.current_wait.is_some(), keep_wait, "{event}");
	assert_eq!(snapshot.effects.lease, super::machine::LeaseEffect::Release);
	assert_eq!(
		snapshot.causes.last_transient_error,
		Some(crate::run_state::TransientError::Database)
	);
	assert_eq!(snapshot.causes.terminal_cause, None);
	assert_eq!(serde_json::to_value(&run).unwrap(), before);
	assert_eq!(
		snapshot.pending["recovery"]["lease_recoveries"],
		Value::Null
	);
}
#[rstest]
#[case::sources(RunEventKind::SourcesObserved)]
#[case::degraded(RunEventKind::SemanticDegraded)]
#[case::skill_rendering(RunEventKind::SkillRenderingPinned)]
#[case::goal(RunEventKind::GoalCheckpoint)]
#[case::mcp(RunEventKind::McpCheckpoint)]
#[case::memory_recall(RunEventKind::MemoryRecallPinned)]
#[case::summary_revoked(RunEventKind::ContextSummaryRevoked)]
#[case::early_abandonment(RunEventKind::UnassignedTasksAbandoned)]
fn lease_retaining_checkpoints_keep_the_lease_recovery_count(
	run: Run,
	#[case] event: RunEventKind,
) {
	assert!(event.retains_lease());
	let snapshot = run.worker_snapshot(event).unwrap();
	assert_eq!(snapshot.effects.lease, super::machine::LeaseEffect::Keep);
	assert_eq!(snapshot.pending["recovery"]["lease_recoveries"], 1);
}
#[rstest]
fn only_a_scheduled_decider_retry_carries_its_count_to_the_next_lease(mut run: Run) {
	run.recovery.decider_retry = 2;
	let scheduled = run.worker_snapshot(RunEventKind::DeciderRetrying).unwrap();
	assert_eq!(scheduled.pending["recovery"]["decider_retry"], 2);
	for event in [
		RunEventKind::Retrying,
		RunEventKind::SemanticRetrying,
		RunEventKind::ModelCompleted,
	] {
		let snapshot = run.worker_snapshot(event).unwrap();
		assert_eq!(
			snapshot.pending["recovery"]["decider_retry"],
			Value::Null,
			"{event}"
		);
	}
}
#[rstest]
fn only_a_scheduled_node_retry_carries_its_count_to_the_next_lease(mut run: Run) {
	run.recovery.node_retry = 3;
	let scheduled = run.worker_snapshot(RunEventKind::NodeRetrying).unwrap();
	assert_eq!(scheduled.pending["recovery"]["node_retry"], 3);
	for event in [
		RunEventKind::Retrying,
		RunEventKind::DeciderRetrying,
		RunEventKind::ModelCompleted,
	] {
		let snapshot = run.worker_snapshot(event).unwrap();
		assert_eq!(
			snapshot.pending["recovery"]["node_retry"],
			Value::Null,
			"{event}"
		);
	}
}
#[rstest]
fn a_node_pause_drops_the_retry_count_and_never_comes_from_a_step_save(mut run: Run) {
	run.recovery.node_retry = 3;
	assert!(run.worker_snapshot(RunEventKind::NodeUnreachable).is_err());
	let paused = machine::next(
		RunSlot::from_run(&run),
		RunEvent::Observed(machine::StepObservation::PauseRequested {
			kind: crate::intervention::Kind::OutageExhausted,
			event_kind: RunEventKind::NodeUnreachable,
			source: crate::entities::ControlSource::System,
			detail: "Node unreachable".into(),
			identity_refresh_scheduled: false,
			account_suspension_epoch: None,
			semantic_reason: None,
			context_reason: None,
		}),
		run.updated_at,
	)
	.unwrap();
	assert_eq!(paused.slot.recovery.node_retry, 0);
	assert_eq!(
		paused.slot.active_intervention,
		Some(crate::intervention::Kind::OutageExhausted)
	);
}
#[rstest]
fn absent_diagnostics_and_retries_remain_absent_for_retry_events(mut run: Run) {
	run.causes = Default::default();
	run.recovery.retry = None;
	run.recovery.lease_recoveries = 0;
	let snapshot = run.worker_snapshot(RunEventKind::Retrying).unwrap();
	assert_eq!(snapshot.causes, Default::default());
	assert_eq!(snapshot.pending["recovery"]["retry"], Value::Null);
	assert_eq!(snapshot.pending, run.stored_pending().unwrap());
}
