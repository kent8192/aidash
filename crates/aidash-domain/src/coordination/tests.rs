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
#[case::not_applied(
	Refusal::ChangeNotApplied { words: words() },
	"change_not_applied",
	"Nothing was changed: the document has violations, which are quoted here."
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
#[case::hidden(BlockedCause::Forbidden { reason: ForbiddenReason::NotVisible })]
#[case::absent(BlockedCause::NotFound)]
fn a_hidden_resource_reads_as_absent_and_is_not_quoted(#[case] cause: BlockedCause) {
	let refusal = Refusal::Blocked {
		cause,
		words: words(),
	};

	let explanation = refusal.explain();

	assert_eq!(explanation.code(), crate::forbidden::not_found().code());
	assert!(explanation.quotes().is_empty());
}

#[rstest]
#[case::refused(Refusal::ProposalUnderReview { proposal: ID }.receipt("refused"), "rejected")]
#[case::kept(Refusal::FollowUpRefused { words: words() }.after_kept_part(), "failed")]
#[case::failed_in_work(
	Refusal::Blocked { cause: BlockedCause::Conflict, words: words() }.receipt("failed"),
	"failed"
)]
#[case::unknown(
	Refusal::ConfigurationOutcomeUnknown { words: words() }.receipt("uncertain"),
	"uncertain"
)]
fn a_receipt_reads_by_its_status_and_what_was_kept(#[case] receipt: Value, #[case] status: &str) {
	let result = serde_json::to_value(ReceiptRefusal::result(&receipt).unwrap()).unwrap();

	assert_eq!(result["status"], status, "{result}");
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

#[rstest]
#[case::hidden(task::TaskRefusal::NotVisible, "not_found")]
#[case::own(
	task::TaskRefusal::OwnTaskUnreadable { task: ID, words: words() },
	"own_task_unreadable"
)]
#[case::origin(task::TaskRefusal::OriginDiffers, "task_origin_differs")]
#[case::target(
	task::TaskRefusal::DelegationTargetNotMember,
	"delegation_target_not_member"
)]
#[case::authority(
	task::TaskRefusal::DelegatedUnderOtherAuthority,
	"delegated_under_other_authority"
)]
#[case::remote_goal(task::TaskRefusal::RemoteGoalPinned, "remote_goal_pinned")]
#[case::unrecorded(
	task::TaskRefusal::DelegationUnrecorded { task: Some(ID), words: words() },
	"delegation_unrecorded"
)]
fn a_task_refusal_has_its_own_code(#[case] refusal: task::TaskRefusal, #[case] code: &str) {
	assert_eq!(Refusal::Task(refusal).explain().code().as_str(), code);
}

#[rstest]
fn an_unrecorded_delegation_names_the_task_and_is_uncertain() {
	let receipt = Refusal::Task(task::TaskRefusal::DelegationUnrecorded {
		task: Some(ID),
		words: words(),
	})
	.receipt("uncertain");

	let result = serde_json::to_value(ReceiptRefusal::result(&receipt).unwrap()).unwrap();

	assert_eq!(result["status"], "uncertain", "{result}");
	assert_eq!(
		result["error"]["message"],
		format!(
			"A step after the target Node acted failed, so Task {ID} may be delegated there; the cause is quoted here."
		)
	);
}

#[rstest]
#[case::tool(
	crate::subnodes::Refusal::CreatorTool("shell".into()),
	"subnode_tool_outside_creator",
	Some("shell")
)]
#[case::leader(
	crate::subnodes::Refusal::LeaderNotMember,
	"subnode_leader_not_member",
	None
)]
#[case::ended(crate::subnodes::Refusal::Ended, "subnode_ended", None)]
#[case::member(
	crate::subnodes::Refusal::MemberUnavailable("agent@2.0.0".into()),
	"subnode_member_unavailable",
	Some("agent@2.0.0")
)]
fn a_subnode_refusal_quotes_only_the_item(
	#[case] refusal: crate::subnodes::Refusal,
	#[case] code: &str,
	#[case] item: Option<&str>,
) {
	let explanation = Refusal::Subnode(refusal).explain();

	assert_eq!(explanation.code().as_str(), code);
	assert_eq!(explanation.quotes().first().map(|quote| quote.text()), item);
}

#[rstest]
#[case::replay_safe("file_read", "failed")]
#[case::unsafe_tool("live_preview_start", "uncertain")]
fn an_error_after_work_does_not_claim_that_nothing_ran(#[case] tool: &str, #[case] status: &str) {
	assert_eq!(status_after_work(tool), status);
}

fn violating() -> Value {
	json!({"violations":[
		{"rule":"form","code":"a","path":"/a","message":"first"},
		{"rule":"form","code":"b","path":"/b","message":"second"}
	]})
}

#[rstest]
#[case::topology("topology_apply")]
#[case::plan("task_plan_apply")]
#[case::handoff("work_handoff")]
fn a_change_that_broke_a_rule_is_rejected_with_every_violation(#[case] op: &str) {
	let receipt = unapplied(op, violating());

	assert_eq!(receipt["violations"], violating()["violations"]);
	let result = serde_json::to_value(ReceiptRefusal::result(&receipt).unwrap()).unwrap();
	assert_eq!(result["status"], "rejected", "{result}");
	assert_eq!(result["error"]["code"], "change_not_applied", "{result}");
	let quoted: Value =
		serde_json::from_str(result["error"]["quotes"][0]["text"].as_str().unwrap()).unwrap();
	assert_eq!(quoted, violating()["violations"]);
}

#[rstest]
#[case::check("topology_check", violating())]
#[case::draft("playbook_draft", violating())]
#[case::applied("topology_apply", json!({"revision":2,"violations":[]}))]
#[case::preview("topology_apply", json!({"revision":2,"violations":[{"code":"a"}]}))]
#[case::nothing_found("task_plan_apply", json!({"violations":[]}))]
fn other_answers_are_left_as_they_are(#[case] op: &str, #[case] answer: Value) {
	assert_eq!(unapplied(op, answer.clone()), answer);
}

#[rstest]
fn a_replayed_receipt_gives_the_same_answer() {
	let first = unapplied("topology_apply", violating());

	assert_eq!(unapplied("topology_apply", violating()), first);
	assert_eq!(unapplied("topology_apply", first.clone()), first);
}

#[rstest]
#[case::catalog(
	crate::federation::execution::Refusal::CatalogApproval,
	"target_catalog_approval",
	SameCall::FailsAgain
)]
#[case::policy(
	crate::federation::execution::Refusal::Policy,
	"target_policy_denied",
	SameCall::FailsAgain
)]
#[case::node_use(
	crate::federation::execution::Refusal::NodeUseDenied,
	"target_node_use_denied",
	SameCall::FailsAgain
)]
#[case::unreachable(
	crate::federation::execution::Refusal::NodeUnreachable,
	"target_node_unreachable",
	SameCall::Unknown
)]
#[case::changed(
	crate::federation::execution::Refusal::DefinitionChanged,
	"target_definition_changed",
	SameCall::MaySucceed
)]
#[case::unclassified(
	crate::federation::execution::Refusal::ReceiverRefused(
		crate::federation::execution::ReceiverRefusal::Unclassified
	),
	"target_refused",
	SameCall::Unknown
)]
fn a_target_refusal_has_its_own_code(
	#[case] reason: crate::federation::execution::Refusal,
	#[case] code: &str,
	#[case] same_call: SameCall,
) {
	let explanation = Refusal::Task(task::TaskRefusal::TargetRefused(reason)).explain();

	assert_eq!(explanation.code().as_str(), code);
	assert_eq!(explanation.same_call(), same_call);
}

#[rstest]
fn an_unanswered_admission_names_the_task_and_claims_no_outcome() {
	let explanation = Refusal::Task(task::TaskRefusal::AdmissionUnanswered { task: ID }).explain();

	assert_eq!(explanation.same_call(), SameCall::Unknown);
	assert!(
		explanation
			.message()
			.to_string()
			.contains(&format!("Task {ID} may or may not be admitted"))
	);
}
