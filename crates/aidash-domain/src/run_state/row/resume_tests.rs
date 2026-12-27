use super::*;
use rstest::{fixture, rstest};
use serde_json::json;

#[fixture]
fn raw() -> RawRun {
	serde_json::from_value(json!({
        "id":Uuid::from_u128(1),"task_id":Uuid::from_u128(2),"thread_id":Uuid::from_u128(3),
        "node":"brave-otter-k3m9q2xa","home_node":"aidash://home/brave-otter-k3m9q2xa","agent_id":"producer","agent_version":"1",
        "phase":"THINKING","control":"PAUSED","step":3,"revision":7,
        "observed_input_seq":9,"ledger_worker_ready":true,"error":"semantic pause",
        "lease_owner":null,"updated_at":"2030-01-01T00:00:00Z",
        "context":Context::default(),
        "pending":{"state_version":1,"data":{"force_thread_read_compaction":true,
            "deferred_thread_read":null,"deferred_skill_read":null,"deferred_thread_observation":null,
            "selected_media":[],"media_intake_through_seq":6,"deferred_run_message_reads":[Uuid::from_u128(4)]},
            "recovery":{"semantic_reason":"retries_exhausted","retry":{"count":3,"at":"2030-01-01T00:00:00Z"},"lease_recoveries":1}}
    })).unwrap()
}
#[rstest]
fn a_plain_pause_releases_its_wait_without_rewriting_pending(mut raw: RawRun) {
	raw.pending["recovery"] = json!({"retry":null});
	raw.metadata
		.causes
		.wait(WaitKind::Person, "route unavailable", None);
	let update = raw.resume_update(None).unwrap();
	assert!(update.pending.is_none());
	assert_eq!(update.wait, ResumeWait::Clear);

	raw.metadata.control = RunControl::Active;
	assert_eq!(raw.resume_update(None).unwrap().wait, ResumeWait::Keep);
}

#[rstest]
fn a_recovery_rewrite_preserves_a_live_timer_wait(mut raw: RawRun) {
	raw.metadata.phase = RunPhase::Waiting;
	raw.pending["data"] = json!({
		"reason":"timer","wake_at":"2030-01-01T00:00:00Z","resume":{"phase":"READY","data":{}}
	});
	raw.metadata
		.causes
		.wait(WaitKind::Service, "waiting for a timer", None);
	let update = raw.resume_update(None).unwrap();
	assert_eq!(update.pending.unwrap()["data"], raw.pending["data"]);
	assert_eq!(update.wait, ResumeWait::Keep);
}

#[rstest]
fn a_system_pause_over_a_timer_restores_the_timer_in_the_locked_update(mut raw: RawRun) {
	raw.metadata.phase = RunPhase::Waiting;
	raw.metadata.control_source = crate::ControlSource::System;
	raw.pending["data"] = json!({
		"reason":"timer","wake_at":"2030-01-01T00:00:00Z","resume":{"phase":"READY","data":{}}
	});
	raw.pending["recovery"] = json!({"retry":null});
	raw.metadata
		.causes
		.wait(WaitKind::Person, "authority withdrawn", None);
	let update = raw.resume_update(None).unwrap();
	assert!(update.pending.is_none());
	assert!(matches!(
		update.wait,
		ResumeWait::Restore(CurrentWait {
			kind: WaitKind::Service,
			..
		})
	));
}

#[rstest]
fn queue_hold_fenced_run_refuses_ordinary_resume(mut raw: RawRun) {
	raw.pending["recovery"]["queue_hold_fenced"] = json!(true);
	let err = raw.resumed_pending().unwrap_err();
	assert!(
		matches!(err, crate::Error::Conflict(_)),
		"expected Conflict for queue_hold_fenced resume, got {err:?}"
	);
}

#[rstest]
fn manual_semantic_retry_clears_only_its_reason_and_schedule_and_preserves_the_continuation(
	raw: RawRun,
) {
	let result = raw.resumed_pending().unwrap().unwrap();
	assert_eq!(result["data"], raw.pending["data"]);
	assert_eq!(result["state_version"], json!(1));
	assert_eq!(
		result["recovery"],
		json!({"retry":null,"lease_recoveries":1,"decision_cycle":1})
	);
	assert_eq!(
		raw.pending["recovery"]["semantic_reason"],
		json!("retries_exhausted")
	);
	assert_eq!(raw.revision, 7);
	assert_eq!(raw.control, RunControl::Paused);
}
#[rstest]
#[case::active(RunControl::Active)]
#[case::cancelled(RunControl::Cancelled)]
fn a_nonpaused_run_keeps_its_existing_semantic_schedule(
	mut raw: RawRun,
	#[case] control: RunControl,
) {
	raw.metadata.control = control;
	assert_eq!(raw.resumed_pending().unwrap(), None);
}
#[rstest]
fn a_pause_without_a_semantic_reason_does_not_clear_ordinary_recovery(mut raw: RawRun) {
	raw.pending["recovery"]
		.as_object_mut()
		.unwrap()
		.remove("semantic_reason");
	assert_eq!(raw.resumed_pending().unwrap(), None);
}
#[rstest]
fn each_manual_retry_starts_a_new_decision_cycle(mut raw: RawRun) {
	raw.pending["recovery"]["decision_cycle"] = json!(4);
	let result = raw.resumed_pending().unwrap().unwrap();
	assert_eq!(result["recovery"]["decision_cycle"], json!(5));
}
#[rstest]
fn manual_context_retry_clears_its_typed_reason_and_schedule(mut raw: RawRun) {
	let recovery = raw.pending["recovery"].as_object_mut().unwrap();
	recovery.remove("semantic_reason");
	recovery.insert("context_reason".into(), json!("output_truncated"));
	let result = raw.resumed_pending().unwrap().unwrap();
	assert_eq!(result["data"], raw.pending["data"]);
	assert_eq!(
		result["recovery"],
		json!({"retry":null,"lease_recoveries":1,"decision_cycle":1})
	);
}
#[rstest]
fn a_manual_retry_of_a_semantic_pause_names_its_cause(raw: RawRun) {
	assert_eq!(
		raw.manual_semantic_retry().unwrap(),
		Some(crate::semantic::Failure::RetriesExhausted)
	);
}
#[rstest]
#[case::active(RunControl::Active)]
#[case::cancelled(RunControl::Cancelled)]
fn only_a_paused_run_opens_a_retry_cycle(mut raw: RawRun, #[case] control: RunControl) {
	raw.metadata.control = control;
	assert_eq!(raw.manual_semantic_retry().unwrap(), None);
}
#[rstest]
fn a_context_pause_does_not_open_a_retry_cycle(mut raw: RawRun) {
	let recovery = raw.pending["recovery"].as_object_mut().unwrap();
	recovery.remove("semantic_reason");
	recovery.insert("context_reason".into(), json!("output_truncated"));
	assert_eq!(raw.manual_semantic_retry().unwrap(), None);
}
#[rstest]
#[case::unsupported_state("state")]
#[case::incomplete_pending("pending")]
#[case::malformed_context("context")]
fn executable_resumes_reject_corrupt_state_instead_of_inventing_defaults(
	mut raw: RawRun,
	#[case] field: &str,
) {
	match field {
		"state" => raw.pending["state_version"] = json!(2),
		"pending" => raw.pending = Value::Null,
		"context" => raw.context = Value::Null,
		_ => panic!("unknown field"),
	}
	assert!(raw.resumed_pending().is_err());
}
#[rstest]
fn a_failure_delivery_can_resume_without_decoding_a_corrupt_diagnostic_context(mut raw: RawRun) {
	raw.metadata.phase = RunPhase::Waiting;
	raw.context = Value::Null;
	raw.pending["data"] = json!({"reason":"failure_delivery","target":"CANCELLED",
        "wake_at":"2030-01-01T00:00:00Z","last_delivery_error":"peer unavailable"});
	let result = raw.resumed_pending().unwrap().unwrap();
	assert_eq!(result["data"], raw.pending["data"]);
	assert_eq!(
		result["recovery"],
		json!({"retry":null,"lease_recoveries":1,"decision_cycle":1})
	);
	assert!(raw.decode().is_err());
}

#[rstest]
fn inspection_omits_source_text_while_storage_preserves_the_retry_cache(mut raw: RawRun) {
	let mut context = Context::default();
	context.source_observation = Some(
		crate::context::sources::SourceObservation::new(
			"0:0:0".into(),
			"sha256:fixture".into(),
			json!({"skill_context":"private-source-text"}),
		)
		.unwrap(),
	);

	let contribution = crate::context::source::SourceContribution {
		placement: None,
		mandatory: false,
		identity: crate::context::source::CandidateIdentity {
			source: crate::registry::bindings::QualifiedRef::builtin(
				"aidash://node",
				"private-source-identity",
			),
			item: "private-item".into(),
			revision: "r1".into(),
			range: None,
		},
		content: json!("private-contribution-text"),
		provenance: vec![],
		dependencies: vec![],
		completeness: crate::context::source::Completeness::Complete,
		detail: None,
		fetched_digest: crate::registry::rules::digest(&json!("private-contribution-text")),
		content_digest: crate::registry::rules::digest(&json!("private-contribution-text")),
	};
	context.source_deliveries.push(
		crate::context::source::accepted_delivery(
			&contribution,
			crate::registry::rules::digest(&json!("private-request")),
			uuid::Uuid::from_u128(9),
		)
		.unwrap(),
	);
	context.source_contributions.push(contribution);
	raw.context = serde_json::to_value(&context).unwrap();
	let restored: Context = serde_json::from_value(raw.context.clone()).unwrap();
	assert_eq!(
		restored.source_observation.as_ref().unwrap().content,
		json!({"skill_context":"private-source-text"})
	);
	let inspection = serde_json::to_value(raw.inspect()).unwrap();
	assert!(inspection["context"].get("source_observation").is_none());
	assert!(!inspection.to_string().contains("private-source-text"));
	assert_eq!(restored.source_contributions.len(), 1);
	assert_eq!(restored.source_deliveries.len(), 1);
	assert!(!inspection.to_string().contains("private-contribution-text"));
	assert!(!inspection.to_string().contains("private-source-identity"));
	for field in [
		"source_contributions",
		"source_deliveries",
		"source_selections",
	] {
		assert!(inspection["context"].get(field).is_none());
	}
	let schema = serde_json::to_value(schemars::schema_for!(RunInspection)).unwrap();
	assert!(!schema.to_string().contains("source_observation"));
	for field in [
		"source_contributions",
		"source_deliveries",
		"source_selections",
	] {
		assert!(!schema.to_string().contains(field));
	}
}
#[rstest]
fn resuming_forgets_the_paused_call_and_keeps_declined_calls(mut raw: RawRun) {
	let recovery = raw.pending["recovery"].as_object_mut().unwrap();
	recovery.remove("semantic_reason");
	recovery.insert(
		"paused_call".into(),
		json!({"key":"run:1:0","index":0,"replay_safe":true,"tool":"task_delegate","kind":"policy"}),
	);
	recovery.insert(
		"declined_calls".into(),
		json!([{"key":"run:1:1","kind":"catalog_approval"}]),
	);
	let result = raw.resumed_pending().unwrap().unwrap();
	assert_eq!(result["data"], raw.pending["data"]);
	assert!(result["recovery"].get("paused_call").is_none());
	assert_eq!(
		result["recovery"]["declined_calls"],
		json!([{"key":"run:1:1","kind":"catalog_approval"}])
	);
	// An authority pause does not start a new Decider cycle.
	assert!(result["recovery"].get("decision_cycle").is_none());
}
#[rstest]
fn recovery_carries_a_paused_call_and_declined_calls_round_trip() {
	let recovery: crate::RecoveryState = serde_json::from_value(json!({
		"paused_call":{"key":"run:1:0","index":0,"replay_safe":false,"tool":"task_delegate","kind":"other_node"},
		"declined_calls":[{"key":"run:1:2","kind":"agent_configuration"}],
		"retry":null
	}))
	.unwrap();
	let again: crate::RecoveryState =
		serde_json::from_value(serde_json::to_value(&recovery).unwrap()).unwrap();
	assert_eq!(again.paused_call, recovery.paused_call);
	assert_eq!(again.declined_calls, recovery.declined_calls);
	let plain: crate::RecoveryState = serde_json::from_value(json!({"retry":null})).unwrap();
	let wire = serde_json::to_value(&plain).unwrap();
	assert!(wire.get("paused_call").is_none() && wire.get("declined_calls").is_none());
}
#[rstest]
fn resuming_after_a_node_did_not_answer_gives_a_fresh_set_of_retries(mut raw: RawRun) {
	let recovery = raw.pending["recovery"].as_object_mut().unwrap();
	recovery.remove("semantic_reason");
	recovery.insert("node_retry".into(), json!(5));
	recovery.insert(
		"retry".into(),
		json!({"count":5,"at":"2030-01-01T00:00:00Z"}),
	);
	let result = raw.resumed_pending().unwrap().unwrap();
	assert_eq!(result["data"], raw.pending["data"]);
	// The count and the schedule go; the decision cycle does not move.
	assert_eq!(
		result["recovery"],
		json!({"retry":null,"lease_recoveries":1})
	);
}
#[rstest]
fn a_pause_that_asked_no_retry_of_a_node_is_left_alone(mut raw: RawRun) {
	raw.pending["recovery"]
		.as_object_mut()
		.unwrap()
		.remove("semantic_reason");
	assert_eq!(raw.resumed_pending().unwrap(), None);
}

#[rstest]
fn a_resumed_run_keeps_its_media_eviction_boundary(mut raw: RawRun) {
	let key = crate::media::MediaKey { seq: 2, index: 1 };
	raw.context["media_replay"] = json!({"left_out_through": key});
	let context: Context = serde_json::from_value(raw.context.clone()).unwrap();
	assert_eq!(context.media_replay.left_out_through, Some(key));
	assert_eq!(
		raw.resumed_pending().unwrap().unwrap()["data"],
		raw.pending["data"]
	);
}

#[rstest]
fn recompaction_requires_the_current_default_pause_and_only_extends_it_once(mut raw: RawRun) {
	use crate::context::recovery::{SummaryAllowance, SummaryScope};
	let id = Uuid::new_v4();
	let pause = json!({"pause_id":id, "scope":"until_accepted", "used":8, "limit":8,
		"last_reduction_tokens":127, "needed_tokens":17});
	raw.pending["recovery"] = json!({"context_reason":"summary_allowance_exhausted",
		"summary_exhaustion":pause, "summary_retry_through":43, "retry":null});
	assert!(
		raw.resumed_pending_with_recompaction(Some(Uuid::new_v4()))
			.is_err()
	);
	let ordinary = raw.resumed_pending().unwrap().unwrap();
	assert!(ordinary["recovery"]["manual_summary"].is_null());
	assert!(ordinary["recovery"]["summary_exhaustion"].is_null());
	let manual = raw
		.resumed_pending_with_recompaction(Some(id))
		.unwrap()
		.unwrap();
	assert_eq!(manual["recovery"]["manual_summary"], pause);
	assert_eq!(manual["recovery"]["summary_retry_through"], 43);
	assert_eq!(manual["data"], raw.pending["data"]);
	let grant = decode(raw.phase, manual.clone()).unwrap().1.manual_summary;
	let default = SummaryAllowance {
		scope: SummaryScope::UntilAccepted,
		limit: 8,
	};
	assert!(default.permits(8, grant));
	assert!(!default.permits(9, grant));
	assert!(
		!SummaryAllowance {
			scope: SummaryScope::Run,
			limit: 8
		}
		.permits(8, grant)
	);
	raw.pending["recovery"]["summary_exhaustion"]["scope"] = json!("run");
	assert!(raw.resumed_pending_with_recompaction(Some(id)).is_err());
	raw.pending["recovery"]["summary_exhaustion"] = pause;
	raw.pending["recovery"]["context_reason"] = json!("summary_unavailable");
	assert!(raw.resumed_pending_with_recompaction(Some(id)).is_err());
	raw.pending = manual;
	raw.metadata.control = RunControl::Active;
	assert!(raw.resumed_pending_with_recompaction(Some(id)).is_err());
}
