//! What the Topology, queue, Task and configuration tools say when a call was refused or did
//! not finish (#2199). Each case is serialized under the receipt's `refusal` key.
// A new case must be given its own text, never fall into another's.
#![deny(clippy::wildcard_enum_match_arm)]

// Every row remains a separately named rstest case. Codes and messages are
// literal expectations, independent of the Explain implementation.
#[cfg(test)]
macro_rules! refusal_cases {
	($kind:ident; $($name:ident: $input:expr => $code:literal, $message:literal;)+) => {
		#[rstest::rstest]
		$(#[case::$name($input, $code, $message)])+
		fn a_refusal_has_its_own_code_and_text(
			#[case] refusal: $kind,
			#[case] code: &str,
			#[case] message: &str,
		) {
			let explanation = refusal.explain();
			assert_eq!(explanation.code().as_str(), code);
			assert_eq!(explanation.message().as_str(), message);
		}
	};
}

pub mod call;
pub mod configuration;
pub mod migration;
pub mod plan;
pub mod queue;
pub mod request;
pub mod task;
pub mod team;

use crate::ForbiddenReason;
use crate::agent_result::{
	AgentCode, AgentResult, Explain, Explanation, PART_COMMITTED, Quote, QuoteAuthor, SameCall,
};
use crate::tool::ReceiptRefusal;
use crate::{agent_code, statement};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

/// The code of a receipt of one of these tools that reports an error and names no case.
pub const UNNAMED: AgentCode = agent_code!("unnamed_refusal");

/// Which kind of error stopped a core tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BlockedCause {
	Invalid,
	Conflict,
	NotFound,
	Forbidden { reason: ForbiddenReason },
	ScratchAccessDenied,
}

/// `words` are the sentences of the Node's own code, kept as a quote.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Refusal {
	Blocked {
		cause: BlockedCause,
		words: String,
	},
	EnqueueCircularWait {
		words: String,
	},
	/// `notified` when the team was already sent a notice of the refused ask.
	AskCircularWait {
		words: String,
		notified: bool,
	},
	PilotDecisionRefused {
		words: String,
	},
	QueueResumeRefused {
		words: String,
	},
	PlanChangeUnreadable {
		words: String,
	},
	ProposalUnderReview {
		proposal: Uuid,
	},
	TaskCreatedNotDelegated {
		task: Uuid,
		words: String,
	},
	GoalSetNotDelegated {
		task: Uuid,
		words: String,
	},
	/// The team action is recorded and a step after it was refused.
	FollowUpRefused {
		words: String,
	},
	ConfigurationPartlyApplied {
		words: String,
	},
	ConfigurationOutcomeUnknown {
		words: String,
	},
	ConfigurationUnread {
		words: String,
	},
	/// `words` are the violations of the document, as JSON.
	ChangeNotApplied {
		words: String,
	},
	Task(task::TaskRefusal),
	Subnode(crate::subnodes::Refusal),
	TeamTool(team::TeamToolRefusal),
	Call(call::CallRefusal),
	Configurator(configuration::ConfiguratorRefusal),
	Plan(plan::PlanRefusal),
	Queue(queue::QueueRefusal),
	Migration(migration::MigrationRefusal),
	Request(request::RequestRefusal),
}

impl Explain for Refusal {
	fn explain(&self) -> Explanation {
		use SameCall::{FailsAgain, MaySucceed, Unknown};
		let quoting = |code, message, same_call, author, words: &str| {
			Explanation::new(code, message, same_call).quoting(Quote::new(author, words))
		};
		let node = QuoteAuthor::Node;
		match self {
			Self::Blocked { cause, words } => match cause {
				BlockedCause::Invalid => quoting(
					agent_code!("blocked_invalid_input"),
					statement!("The tool did not accept the call; the reason is quoted here."),
					FailsAgain,
					node,
					words,
				),
				BlockedCause::Conflict => quoting(
					agent_code!("blocked_by_state"),
					statement!(
						"The current state did not allow the call; the reason is quoted here."
					),
					Unknown,
					node,
					words,
				),
				// No quote: absent and hidden read the same.
				BlockedCause::NotFound => crate::forbidden::not_found(),
				// No quote: the words of an authority check can tell what is hidden.
				BlockedCause::Forbidden { reason } => reason.explain(),
				BlockedCause::ScratchAccessDenied => quoting(
					agent_code!("scratch_access_denied"),
					statement!(
						"The Run may not use this Scratch Space tool; the check is quoted here."
					),
					FailsAgain,
					node,
					words,
				),
			},
			Self::EnqueueCircularWait { words } => quoting(
				agent_code!("circular_wait"),
				statement!("Adding these items would make a circular wait, so none were added."),
				Unknown,
				node,
				words,
			),
			Self::AskCircularWait { words, notified } => quoting(
				agent_code!("circular_wait"),
				if *notified {
					statement!(
						"This ask would make a circular wait, so it was not sent. The team was sent a notice of it."
					)
				} else {
					statement!("This ask would make a circular wait, so it was not sent.")
				},
				Unknown,
				node,
				words,
			),
			Self::PilotDecisionRefused { words } => quoting(
				agent_code!("pilot_decision_refused"),
				statement!("The pilot decision was not recorded; the reason is quoted here."),
				Unknown,
				node,
				words,
			),
			Self::QueueResumeRefused { words } => quoting(
				agent_code!("queue_resume_refused"),
				statement!("The Work Queue was not resumed; the reason is quoted here."),
				Unknown,
				node,
				words,
			),
			Self::PlanChangeUnreadable { words } => quoting(
				agent_code!("task_plan_change_unreadable"),
				statement!(
					"The Task Plan change did not pass the checks of its form; the findings are quoted here."
				),
				FailsAgain,
				QuoteAuthor::InputDecoder,
				words,
			),
			Self::ProposalUnderReview { proposal } => Explanation::new(
				agent_code!("proposal_under_review"),
				statement!(
					"Proposal {proposal} is under review. Another proposal can be submitted once the Conductor decides it.",
					proposal = *proposal
				),
				MaySucceed,
			),
			Self::TaskCreatedNotDelegated { task, words } => quoting(
				agent_code!("task_created_not_delegated"),
				statement!(
					"Task {task} was created, but it was not delegated; the reason is quoted here.",
					task = *task
				),
				Unknown,
				node,
				words,
			),
			Self::GoalSetNotDelegated { task, words } => quoting(
				agent_code!("goal_set_not_delegated"),
				statement!(
					"The Goal of Task {task} was set, but the Task was not delegated; the reason is quoted here.",
					task = *task
				),
				Unknown,
				node,
				words,
			),
			Self::FollowUpRefused { words } => quoting(
				agent_code!("follow_up_refused"),
				statement!(
					"The team action was recorded, but a step after it was refused; the reason is quoted here."
				),
				Unknown,
				node,
				words,
			),
			Self::ConfigurationPartlyApplied { words } => quoting(
				agent_code!("configuration_partly_applied"),
				statement!(
					"Part of the configuration change was applied and a later step failed, as quoted here."
				),
				Unknown,
				QuoteAuthor::Service,
				words,
			),
			Self::ConfigurationOutcomeUnknown { words } => quoting(
				agent_code!("configuration_outcome_unknown"),
				statement!(
					"The configuration request was sent and did not report success, so whether it took effect is not known. The answer is quoted here."
				),
				Unknown,
				QuoteAuthor::Service,
				words,
			),
			Self::Task(refusal) => refusal.explain(),
			Self::Subnode(refusal) => refusal.explain(),
			Self::TeamTool(refusal) => refusal.explain(),
			Self::Call(refusal) => refusal.explain(),
			Self::Configurator(refusal) => refusal.explain(),
			Self::Plan(refusal) => refusal.explain(),
			Self::Queue(refusal) => refusal.explain(),
			Self::Migration(refusal) => refusal.explain(),
			Self::Request(refusal) => refusal.explain(),
			Self::ChangeNotApplied { words } => quoting(
				agent_code!("change_not_applied"),
				statement!(
					"Nothing was changed: the document has violations, which are quoted here."
				),
				Unknown,
				node,
				words,
			),
			Self::ConfigurationUnread { words } => quoting(
				agent_code!("configuration_unread"),
				statement!(
					"This part of the overview could not be read; the reason is quoted here."
				),
				MaySucceed,
				QuoteAuthor::Service,
				words,
			),
		}
	}
}

impl Refusal {
	/// The refusal of a call that ran nothing, for `Error::ToolRefused`.
	pub fn refused(self) -> Box<ReceiptRefusal> {
		Box::new(ReceiptRefusal::Coordination(self))
	}

	/// A receipt under `status`, which [`ReceiptRefusal::result`] reads, that names this case.
	pub fn receipt(self, status: &'static str) -> Value {
		json!({"status": status, "refusal": ReceiptRefusal::Coordination(self)})
	}

	/// The receipt of a call that was refused after part of it was kept.
	pub fn after_kept_part(self) -> Value {
		let mut receipt = self.receipt("refused");
		receipt[PART_COMMITTED] = Value::Bool(true);
		receipt
	}
}

/// The status of a stopped core tool whose error may follow part of its work, so that the Agent
/// is not told that nothing ran. A replay-safe tool failed; for any other, whether it took
/// effect is not known.
pub fn status_after_work(tool: &str) -> &'static str {
	if crate::tool::builtin_contract(tool).is_some_and(|contract| contract.replay_safe()) {
		"failed"
	} else {
		"uncertain"
	}
}

/// What the team tool `op` answers when it returned `answer`. A changing call whose document
/// broke a rule answers only the violations: nothing changed, so it is refused. A `revision`
/// says the change was applied. `topology_check` exists to list violations, and
/// `playbook_draft` types its own answers. The stored receipt is left as it is, so a replay
/// reads the same.
pub fn unapplied(op: &str, answer: Value) -> Value {
	if matches!(op, "topology_check" | "playbook_draft")
		|| answer.get("revision").is_some()
		|| answer.get("status").is_some()
	{
		return answer;
	}
	let Some(violations) = answer
		.get("violations")
		.filter(|found| found.as_array().is_some_and(|found| !found.is_empty()))
	else {
		return answer;
	};
	let mut receipt = Refusal::ChangeNotApplied {
		words: violations.to_string(),
	}
	.receipt("refused");
	receipt["violations"] = violations.clone();
	receipt
}

/// Whether `tool` is one of these tools, whose receipts name their refusals.
pub fn owns(tool: &str) -> bool {
	const PREFIXES: &[&str] = &[
		"topology_",
		"queue_",
		"task_",
		"subnode_",
		"node_",
		"goal_",
		"duty_",
		"thread_",
		"event_",
		"workspace_",
	];
	const OTHERS: &[&str] = &[
		"agent_discover",
		"work_handoff",
		"delete_subnode",
		"deliverable_note",
		"human_request",
		"setting_request",
		"ask",
		"pass",
		"work_return",
		"write_note",
		"conductor_ask",
		"report_invalid_input",
		"request_reply",
		"team_stop",
		"taint_confirm",
		"taint_waive",
		"pilot_decide",
	];
	// `workspace_search` is memory's.
	tool != "workspace_search"
		&& (PREFIXES.iter().any(|prefix| tool.starts_with(prefix))
			|| OTHERS.contains(&tool)
			|| crate::tool::configurator::TOOLS.contains(&tool))
}

struct Unnamed<'a>(&'a Value);

impl Explain for Unnamed<'_> {
	fn explain(&self) -> Explanation {
		Explanation::new(
			UNNAMED,
			statement!(
				"The tool refused or failed without naming why; its receipt is quoted here."
			),
			SameCall::Unknown,
		)
		.quoting(Quote::new(QuoteAuthor::Node, self.0.to_string()))
	}
}

/// The result of a builtin's receipt that names no refusal. It is a success, unless it
/// reports an error without naming a case: every such receipt is meant to name one, so it
/// reads as [`UNNAMED`] instead of passing as a success. A configuration tool answers with a
/// body of the Deployment's API, whose fields are never read as an error.
pub fn unnamed(tool: &str, receipt: Value, replay_safe: bool) -> AgentResult {
	let status = receipt.get("status").and_then(Value::as_str);
	let errored = status == Some("refused")
		// A Task itself can hold `blocked`, so only other tools report an error with it.
		|| status == Some("blocked") && !owns(tool)
		|| ["is_error", "isError"]
			.iter()
			.any(|key| receipt.get(key) == Some(&Value::Bool(true)))
		|| receipt.get("error").is_some_and(|error| !error.is_null());
	if !errored || crate::tool::configurator::TOOLS.contains(&tool) {
		return AgentResult::Done { data: receipt };
	}
	if replay_safe {
		AgentResult::failed(&Unnamed(&receipt), true)
	} else {
		AgentResult::uncertain(&Unnamed(&receipt))
	}
}

#[cfg(test)]
mod tests;
