use super::*;
use crate::deliverable::{Completion, Deliverable};
use crate::goal::{Judgment, TaskOutcome, Verdict};
use rstest::rstest;

fn completion(
	outcome: Option<TaskOutcome>,
	verdict: Option<Verdict>,
	harness_failure: bool,
) -> Completion {
	Completion {
		message_id: Uuid::from_u128(7),
		text: "answer".into(),
		report: Vec::new(),
		verdict: verdict.map(|verdict| Judgment {
			unmet_criterion: None,
			correction: None,
			verdict,
			reason: "judged".into(),
		}),
		outcome,
		outcome_reason: None,
		harness_failure: harness_failure.then(|| "no declaration".into()),
		attachments: Vec::new(),
		deliverable: Deliverable::default(),
		fold: None,
		external_agent_signal: None,
	}
}

#[rstest]
#[case::declared(Some(TaskOutcome::CouldNot), None, false, Some(TerminalKind::CouldNot))]
#[case::impossible(
	None,
	Some(Verdict::Impossible),
	false,
	Some(TerminalKind::GoalImpossible)
)]
#[case::declaration_first(
	Some(TaskOutcome::CouldNot),
	Some(Verdict::Impossible),
	false,
	Some(TerminalKind::CouldNot)
)]
#[case::harness(
	Some(TaskOutcome::CouldNot),
	None,
	true,
	Some(TerminalKind::HarnessFailure)
)]
#[case::done(Some(TaskOutcome::Done), None, false, None)]
fn a_final_completion_names_why_the_run_ended(
	#[case] outcome: Option<TaskOutcome>,
	#[case] verdict: Option<Verdict>,
	#[case] harness_failure: bool,
	#[case] expected: Option<TerminalKind>,
) {
	// Act
	let cause = TerminalCause::of_completion(&completion(outcome, verdict, harness_failure));

	// Assert
	assert_eq!(cause.as_ref().map(|cause| cause.kind), expected);
	if let Some(cause) = cause {
		assert_eq!(cause.message, Some(Uuid::from_u128(7)));
	}
}

#[rstest]
fn a_cause_settled_first_survives_a_later_cancel() {
	// Arrange: the Agent declared could_not, then a person cancelled.
	let mut causes = RunCauses::default();
	causes.wait(WaitKind::Database, "busy", Some(TransientError::Database));
	causes.end(TerminalCause {
		message: Some(Uuid::from_u128(7)),
		..TerminalCause::new(TerminalKind::CouldNot)
	});

	// Act
	causes.end(TerminalCause::new(TerminalKind::Cancelled));

	// Assert
	assert_eq!(
		causes.terminal_cause.map(|cause| cause.kind),
		Some(TerminalKind::CouldNot)
	);
	assert_eq!(causes.current_wait, None);
	assert_eq!(causes.last_transient_error, Some(TransientError::Database));
}

#[rstest]
fn another_node_sees_kinds_and_codes_only() {
	// Arrange
	let causes = RunCauses {
		current_wait: Some(CurrentWait {
			kind: WaitKind::Person,
			detail: "the reviewer asked about the private plan".into(),
		}),
		last_transient_error: Some(TransientError::Provider),
		terminal_cause: Some(TerminalCause {
			message: Some(Uuid::from_u128(7)),
			..TerminalCause::new(TerminalKind::CouldNot)
		}),
		..Default::default()
	};

	// Act
	let redacted =
		serde_json::to_value(causes.redact("Remote execution requires attention.")).unwrap();

	// Assert
	assert_eq!(
		redacted,
		serde_json::json!({
			"current_wait": {"kind": "person", "detail": "Remote execution requires attention."},
			"last_transient_error": "provider",
			"terminal_cause": {"kind": "could_not"},
		})
	);
}

#[rstest]
fn what_failed_stays_in_the_run_details() {
	// Arrange: the database refused the Run's save for good.
	let mut causes = RunCauses::default();
	causes.wait(WaitKind::Database, "busy", Some(TransientError::Database));

	// Act
	causes.end(TerminalCause::failed(
		TerminalKind::DatabaseError,
		"duplicate key value violates unique constraint \"tasks_pkey\"",
	));

	// Assert: the details keep the text, a list shows the kind only.
	assert_eq!(
		causes.end_detail(),
		Some("duplicate key value violates unique constraint \"tasks_pkey\"")
	);
	assert_eq!(
		serde_json::to_value(causes.listed()).unwrap()["terminal_cause"],
		serde_json::json!({"kind": "database_error"})
	);
}

#[rstest]
#[case::could_not(TaskOutcome::CouldNot, Some(TerminalKind::CouldNot))]
#[case::done(TaskOutcome::Done, None)]
fn only_a_declared_could_not_ends_the_run_before_its_completion(
	#[case] outcome: TaskOutcome,
	#[case] expected: Option<TerminalKind>,
) {
	// Arrange
	let declaration = crate::goal::OutcomeDeclaration {
		outcome,
		reason: Some("the source files are encrypted".into()),
	};

	// Act
	let cause = TerminalCause::declared(Some(&declaration));

	// Assert: the declared reason travels with the cause.
	assert_eq!(cause.as_ref().map(|cause| cause.kind), expected);
	if expected.is_some() {
		assert_eq!(
			cause.and_then(|cause| cause.detail).as_deref(),
			Some("the source files are encrypted")
		);
	}
}
