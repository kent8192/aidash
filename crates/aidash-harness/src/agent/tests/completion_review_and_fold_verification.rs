//! Completion Review hold (never bypassed by Auto/Bypass/AnswerDeadline)
//! and serial Fold Verification reconciliation / 3rd-failure escalation (ADR 0271).
use super::*;
use aidash_domain::approval_rules::ApprovalMode;

fn finish(run: &mut Run) {
	respond(run, vec![]);
	let step = run.step;
	let state = run.state.tool_mut().unwrap();
	state.response_epoch = i64::from(step) + 1;
	state.response.text = format!("Report version {step}");
}

#[rstest]
#[case(ApprovalMode::Auto)]
#[case(ApprovalMode::Bypass)]
#[tokio::test]
async fn completion_review_parks_run_even_under_auto_or_bypass_and_answer_deadline(
	mut fixture: Fixture,
	#[case] mode: ApprovalMode,
) {
	let review_id = Uuid::from_u128(0x271_001);
	let state = Arc::get_mut(&mut fixture.backend.0).unwrap();
	state.approval_mode = Some(mode);
	state.auto_judging = true;
	state.answer_deadline = Some(1);
	state
		.pre_completion_outcomes
		.lock()
		.unwrap()
		.push_back(PreCompletionOutcome::CompletionReview { review_id });
	state
		.completion_review_states
		.lock()
		.unwrap()
		.push_back(CompletionReviewDecisionState::Pending);

	finish(&mut fixture.run);
	advance_sources(&mut fixture).await.unwrap();

	// Parked in WaitingState::CompletionReview with no deadline, never calling home.complete.
	assert!(!fixture.backend.calls().contains(&"home.complete"));
	assert_eq!(
		last_write(&fixture).0,
		"execution.waiting_for_completion_review"
	);
	let RunState::Waiting(wait) = &fixture.run.state else {
		panic!("expected Waiting state, got {:?}", fixture.run.state);
	};
	assert!(
		matches!(wait.as_ref(), WaitingState::CompletionReview { review_id: id, .. } if *id == review_id)
	);
	assert!(wait.ends_stint());
	assert_eq!(
		fixture.run.input_admission(false, true, false),
		InputAdmission::Refuse(InputRefusal::Finalizing)
	);
	assert_eq!(wait.deadline(), None);
	assert_eq!(wait.request_id(), None);

	// Even when woken with Pending status, Auto/Bypass and AnswerDeadline never auto-approve.
	advance_sources(&mut fixture).await.unwrap();
	assert!(!fixture.backend.calls().contains(&"home.complete"));
	assert!(matches!(
		&fixture.run.state,
		RunState::Waiting(wait) if matches!(wait.as_ref(), WaitingState::CompletionReview { .. })
	));
}

#[rstest]
#[tokio::test]
async fn completion_review_request_changes_and_approve_drive_completion(mut fixture: Fixture) {
	let review_id = Uuid::from_u128(0x271_002);
	let state = Arc::get_mut(&mut fixture.backend.0).unwrap();
	state.pre_completion_outcomes.lock().unwrap().extend([
		PreCompletionOutcome::CompletionReview { review_id },
		PreCompletionOutcome::CompletionReview {
			review_id: Uuid::new_v4(),
		},
	]);
	state.completion_review_states.lock().unwrap().extend([
		CompletionReviewDecisionState::ChangesRequested {
			feedback: "Fix section 2 totals.".into(),
		},
		CompletionReviewDecisionState::Approved,
	]);

	// 1. Agent finishes -> parked in CompletionReview.
	finish(&mut fixture.run);
	advance_sources(&mut fixture).await.unwrap();
	assert!(matches!(
		&fixture.run.state,
		RunState::Waiting(wait) if matches!(wait.as_ref(), WaitingState::CompletionReview { .. })
	));

	// 2. Request Changes -> resumes in Thinking with feedback notice intact.
	advance_sources(&mut fixture).await.unwrap();
	assert!(matches!(fixture.run.state, RunState::Thinking(_)));
	assert!(fixture.run.context.final_completion.is_none());
	assert_eq!(fixture.run.context.completion_attempt, 1);
	let pending = fixture.run.stored_pending().unwrap();
	let needs = StateRequirements::from_pending(&pending).unwrap();
	assert_eq!(needs.unmet(&[]), ["completion_review_wait"]);
	assert!(fixture.run.context.events().any(|event| {
		matches!(
			event,
			ContextEvent::GoalFeedback {
				notice: GoalNotice::CompletionReviewChangesRequested { feedback }
			} if feedback == "Fix section 2 totals."
		)
	}));
	assert!(!fixture.backend.calls().contains(&"home.complete"));

	// 3. Park again then Approve -> completes Task and marks Run Completed.
	finish(&mut fixture.run);
	advance_sources(&mut fixture).await.unwrap();
	assert!(matches!(
		&fixture.run.state,
		RunState::Waiting(wait) if matches!(wait.as_ref(), WaitingState::CompletionReview { .. })
	));

	let frozen = last_write(&fixture).1;
	*fixture.backend.0.complete_error.lock().unwrap() = Some(Error::TransactionPending);
	assert!(matches!(
		advance_sources(&mut fixture).await,
		Err(Error::TransactionPending)
	));
	assert!(fixture.backend.0.published.lock().unwrap().is_empty());
	fixture.run = frozen;
	fixture
		.backend
		.0
		.completion_review_states
		.lock()
		.unwrap()
		.push_back(CompletionReviewDecisionState::Approved);
	advance_sources(&mut fixture).await.unwrap();
	assert_eq!(
		*fixture.backend.0.published.lock().unwrap(),
		["Report version 1"]
	);
	assert!(matches!(fixture.run.state, RunState::Completed(_)));
	assert!(fixture.backend.calls().contains(&"home.complete"));
	assert_eq!(
		fixture.backend.0.task.lock().unwrap().status,
		TaskStatus::Completed
	);
}

#[rstest]
#[tokio::test]
async fn fold_verification_reconciles_twice_then_escalates_on_third_failure(mut fixture: Fixture) {
	let state = Arc::get_mut(&mut fixture.backend.0).unwrap();
	state.pre_completion_outcomes.lock().unwrap().extend([
		PreCompletionOutcome::Reconcile {
			feedback: "attempt 1 failed: test_sum failed".into(),
		},
		PreCompletionOutcome::Reconcile {
			feedback: "attempt 2 failed: still mismatched".into(),
		},
		PreCompletionOutcome::Escalated {
			detail: "Fold verification failed 3 times.".into(),
		},
	]);

	// Attempt 1 & 2 -> Reconcile to Thinking with GoalNotice::FoldVerificationFailed.
	for attempt in 1..=2 {
		finish(&mut fixture.run);
		advance_sources(&mut fixture).await.unwrap();
		assert!(matches!(&fixture.run.state, RunState::Waiting(wait)
			if wait.ends_stint() && wait.deadline().is_some_and(|at| at <= chrono::Utc::now())));
		assert_eq!(fixture.run.context.completion_attempt, attempt);
		assert!(
			completion_review::feedback(&fixture.run)
				.unwrap()
				.starts_with(&format!("attempt {attempt}"))
		);
		assert_eq!(
			last_write(&fixture).0,
			"execution.fold_verification_reconcile"
		);
		assert!(!fixture.backend.calls().contains(&"home.complete"));
		advance_sources(&mut fixture).await.unwrap();
		assert!(matches!(fixture.run.state, RunState::Thinking(_)));
	}

	// Attempt 3 -> System pause + FoldVerificationFailed intervention.
	finish(&mut fixture.run);
	advance_sources(&mut fixture).await.unwrap();
	assert_eq!(fixture.run.control, RunControl::Paused);
	assert_eq!(fixture.run.control_source, ControlSource::System);
	assert_eq!(last_write(&fixture).0, "execution.fold_verification_failed");
	assert!(!fixture.backend.calls().contains(&"home.complete"));
}

#[rstest]
#[tokio::test]
async fn direct_seat_reconciles_then_revises_in_a_fresh_session_without_a_model(
	mut fixture: Fixture,
) {
	let seat = external_agent_seat::tests::sample_seat();
	fixture.run.agent_id.clone_from(&seat.entry.id);
	fixture.run.context = Context::admitted_external_agent(seat, Default::default());
	let state = &fixture.backend.0;
	state.pre_completion_outcomes.lock().unwrap().extend([
		PreCompletionOutcome::Reconcile {
			feedback: "Mismatched totals".into(),
		},
		PreCompletionOutcome::CompletionReview {
			review_id: Uuid::new_v4(),
		},
		PreCompletionOutcome::CompletionReview {
			review_id: Uuid::new_v4(),
		},
	]);
	state.completion_review_states.lock().unwrap().extend([
		CompletionReviewDecisionState::ChangesRequested {
			feedback: "Change the heading".into(),
		},
		CompletionReviewDecisionState::Approved,
	]);
	// Each wake must save a runnable turn before dispatch opens a new Stint.
	for phase in [
		RunPhase::ToolCall,
		RunPhase::Waiting,
		RunPhase::ToolCall,
		RunPhase::Waiting,
		RunPhase::ToolCall,
		RunPhase::Waiting,
		RunPhase::Completed,
	] {
		advance_sources(&mut fixture).await.unwrap();
		assert_eq!(fixture.run.phase(), phase);
	}
	let jobs = fixture.backend.0.seat_jobs.lock().unwrap();
	assert_eq!(jobs.len(), 3);
	assert_ne!(jobs[0].idempotency_key, jobs[1].idempotency_key);
	assert_ne!(jobs[1].idempotency_key, jobs[2].idempotency_key);
	assert!(jobs[1].prompt.contains("Mismatched totals"));
	assert!(jobs[2].prompt.contains("Change the heading"));
	assert!(jobs.iter().all(|job| job.continue_from_exchange.is_none()));
	assert_eq!(
		*fixture.backend.0.published.lock().unwrap(),
		["Files updated"]
	);
	assert!(fixture.backend.0.requests.lock().unwrap().is_empty());
}
