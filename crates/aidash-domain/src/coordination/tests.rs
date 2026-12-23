use super::*;
use rstest::rstest;

const ID: Uuid = Uuid::nil();

fn words() -> String {
	"the words".into()
}

#[rstest]
#[case::invalid(
	Refusal::Blocked { cause: BlockedCause::Invalid, words: words() },
	"blocked_invalid_input",
	"The tool did not accept the call; the reason is quoted here."
)]
#[case::conflict(
	Refusal::Blocked { cause: BlockedCause::Conflict, words: words() },
	"blocked_by_state",
	"The current state did not allow the call; the reason is quoted here."
)]
#[case::forbidden(
	Refusal::Blocked { cause: BlockedCause::Forbidden { reason: None }, words: words() },
	"blocked_forbidden",
	"The Run's authority did not allow the call."
)]
#[case::scratch(
	Refusal::Blocked { cause: BlockedCause::ScratchAccessDenied, words: words() },
	"scratch_access_denied",
	"The Run may not use this Scratch Space tool; the check is quoted here."
)]
#[case::enqueue(
	Refusal::EnqueueCircularWait { words: words() },
	"circular_wait",
	"Adding these items would make a circular wait, so none were added."
)]
#[case::ask(
	Refusal::AskCircularWait { words: words(), notified: false },
	"circular_wait",
	"This ask would make a circular wait, so it was not sent."
)]
#[case::ask_notified(
	Refusal::AskCircularWait { words: words(), notified: true },
	"circular_wait",
	"This ask would make a circular wait, so it was not sent. The team was sent a notice of it."
)]
#[case::pilot(
	Refusal::PilotDecisionRefused { words: words() },
	"pilot_decision_refused",
	"The pilot decision was not recorded; the reason is quoted here."
)]
#[case::resume(
	Refusal::QueueResumeRefused { words: words() },
	"queue_resume_refused",
	"The Work Queue was not resumed; the reason is quoted here."
)]
#[case::plan_change(
	Refusal::PlanChangeUnreadable { words: words() },
	"task_plan_change_unreadable",
	"The Task Plan change did not pass the checks of its form; the findings are quoted here."
)]
#[case::under_review(
	Refusal::ProposalUnderReview { proposal: ID },
	"proposal_under_review",
	"Proposal 00000000-0000-0000-0000-000000000000 is under review. Another proposal can be submitted once the Conductor decides it."
)]
#[case::created(
	Refusal::TaskCreatedNotDelegated { task: ID, words: words() },
	"task_created_not_delegated",
	"Task 00000000-0000-0000-0000-000000000000 was created, but it was not delegated; the reason is quoted here."
)]
#[case::goal(
	Refusal::GoalSetNotDelegated { task: ID, words: words() },
	"goal_set_not_delegated",
	"The Goal of Task 00000000-0000-0000-0000-000000000000 was set, but the Task was not delegated; the reason is quoted here."
)]
#[case::follow_up(
	Refusal::FollowUpRefused { words: words() },
	"follow_up_refused",
	"The team action was recorded, but a step after it was refused; the reason is quoted here."
)]
#[case::partly(
	Refusal::ConfigurationPartlyApplied { words: words() },
	"configuration_partly_applied",
	"Part of the configuration change was applied and a later step failed, as quoted here."
)]
#[case::outcome_unknown(
	Refusal::ConfigurationOutcomeUnknown { words: words() },
	"configuration_outcome_unknown",
	"The configuration request was sent and did not report success, so whether it took effect is not known. The answer is quoted here."
)]
#[case::unread(
	Refusal::ConfigurationUnread { words: words() },
	"configuration_unread",
	"This part of the overview could not be read; the reason is quoted here."
)]
fn each_case_has_its_code_and_text(
	#[case] refusal: Refusal,
	#[case] code: &str,
	#[case] message: &str,
) {
	let explanation = refusal.explain();

	assert_eq!(explanation.code().as_str(), code);
	assert_eq!(explanation.message().as_str(), message);
}

#[rstest]
fn a_hidden_resource_reads_as_absent_and_is_not_quoted() {
	let refusal = Refusal::Blocked {
		cause: BlockedCause::Forbidden {
			reason: Some(ForbiddenReason::NotVisible),
		},
		words: words(),
	};

	let explanation = refusal.explain();

	assert_eq!(explanation.code(), crate::forbidden::not_found().code());
	assert!(explanation.quotes().is_empty());
}

#[rstest]
#[case::refused(Refusal::ProposalUnderReview { proposal: ID }.receipt("refused"), "rejected")]
#[case::kept(Refusal::FollowUpRefused { words: words() }.after_kept_part(), "failed")]
fn a_refused_receipt_reads_by_what_was_kept(#[case] receipt: Value, #[case] status: &str) {
	let result = serde_json::to_value(ReceiptRefusal::result(&receipt).unwrap()).unwrap();

	assert_eq!(result["status"], status, "{result}");
	assert!(interrupted(&receipt, false).is_none());
}

#[rstest]
#[case::replay_safe(true, "failed")]
#[case::replay_unsafe(false, "uncertain")]
fn a_call_stopped_during_its_work_is_not_rejected(#[case] replay_safe: bool, #[case] status: &str) {
	let mut receipt = Refusal::Blocked {
		cause: BlockedCause::Conflict,
		words: words(),
	}
	.receipt("blocked");
	receipt[MAY_HAVE_RUN] = Value::Bool(true);

	let result = serde_json::to_value(interrupted(&receipt, replay_safe).unwrap()).unwrap();

	assert_eq!(result["status"], status, "{result}");
}

#[rstest]
fn an_unknown_outcome_stays_uncertain() {
	let receipt = Refusal::ConfigurationOutcomeUnknown { words: words() }.receipt("uncertain");

	let result = serde_json::to_value(interrupted(&receipt, true).unwrap()).unwrap();

	assert_eq!(result["status"], "uncertain", "{result}");
}

#[rstest]
#[case::success(serde_json::json!({"status":"recorded"}), "done")]
#[case::old_refusal(serde_json::json!({"status":"refused","reason":"no"}), "uncertain")]
#[case::old_error(serde_json::json!({"error":"no"}), "uncertain")]
fn an_error_without_a_case_never_passes_as_success(#[case] receipt: Value, #[case] status: &str) {
	let result = serde_json::to_value(unnamed("task_create", receipt, false)).unwrap();

	assert_eq!(result["status"], status, "{result}");
}

#[rstest]
#[case("task_create", true)]
#[case("work_return", true)]
#[case("thread_message", true)]
#[case("budget_set", true)]
#[case("workspace_search", false)]
#[case("memory_recall", false)]
#[case("playbook_read", false)]
fn these_tools_are_named(#[case] tool: &str, #[case] owned: bool) {
	assert_eq!(owns(tool), owned, "{tool}");
}

#[rstest]
#[case::blocked_task("task_assign", serde_json::json!({"status":"blocked"}))]
#[case::api_body("aidash_api", serde_json::json!({"status":"refused","error":"a stored field"}))]
fn data_that_looks_like_an_error_stays_done(#[case] tool: &str, #[case] receipt: Value) {
	let result = serde_json::to_value(unnamed(tool, receipt, false)).unwrap();

	assert_eq!(result["status"], "done", "{result}");
}
