//! Why the harness does not yet accept a Run's turn end. Each is a requirement Aidash
//! enforces, stated as what was held and what releases it.

use super::super::{AgentNotice, Means, Notify, Quote, QuoteAuthor, named};
use crate::context::ToldTask;
use crate::{agent_code, statement};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeMap;

/// `tools` are the names of the Run's tools that lead on from here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "goal", rename_all = "snake_case")]
pub enum GoalNotice {
	/// The final answer's attachment list was not valid.
	AnswerInvalid {
		error: String,
	},
	/// The Task asks for a form the final answer does not have (#1657 d21).
	AnswerFormRefused {
		reason: String,
	},
	HoldingWork {
		tools: Vec<String>,
	},
	TasksNotStarted {
		tasks: Vec<String>,
		tools: Vec<String>,
	},
	PlaybookReasonsOwed {
		keys: Vec<String>,
		tools: Vec<String>,
	},
	/// A wait was refused because nothing awaited is still out.
	NothingAwaited,
	/// The Card Writer's gate refused the Conductor's wait or turn end.
	ConductorRefused {
		findings: String,
	},
	/// The Goal judgment found the Goal not yet met.
	NotYetMet {
		source: String,
		reason: String,
	},
	/// Required readers have not committed every page.
	IndependentReadingHeld,
	/// The final answer cited evidence this Run never received.
	CitationsNotReceived {
		invalid: Vec<String>,
	},
	/// The only open subtasks are ones nobody will run.
	TasksUnassigned {
		tasks: Vec<ToldTask>,
	},
	/// Serial Fold Verification failed; Task Layer files remain intact for reconciliation.
	FoldVerificationFailed {
		details: String,
	},
	/// A person requested changes at Completion Review; Task Layer files remain intact.
	CompletionReviewChangesRequested {
		feedback: String,
	},
}

fn offered(tools: &[String]) -> Vec<Means> {
	let bound: BTreeMap<String, ()> = tools.iter().map(|name| (name.clone(), ())).collect();
	tools
		.iter()
		.filter_map(|name| Means::bound(name, &bound))
		.collect()
}

impl Notify for GoalNotice {
	fn notice(&self) -> AgentNotice {
		match self {
			Self::AnswerInvalid { error } => AgentNotice::new(
				agent_code!("answer_not_published"),
				statement!(
					"The final answer was not published because its attachment list is not valid; the check is quoted here. An answer with a valid list is published."
				),
			)
			.quoting(Quote::new(QuoteAuthor::InputDecoder, error)),
			Self::AnswerFormRefused { reason } => AgentNotice::new(
				agent_code!("answer_form_refused"),
				statement!(
					"The final answer was not published because it does not have the form its Task asks for; the check is quoted here. An answer that holds only the corrected final answer is published."
				),
			)
			.quoting(Quote::new(QuoteAuthor::InputDecoder, reason)),
			Self::HoldingWork { tools } => AgentNotice::new(
				agent_code!("work_still_held"),
				statement!(
					"The answer is held: this Run still holds work. It is released when the work is handed on with pass or the Work Queue, or returned with work_return by an Exit Point. A final answer that states why the work cannot be handed on ends the Task."
				),
			)
			.offering(offered(tools)),
			Self::TasksNotStarted { tasks, tools } => AgentNotice::new(
				agent_code!("tasks_not_started"),
				statement!(
					"The turn is held: Tasks of the Task Plan are not started. It is released when each is started or retired. They are named here."
				),
			)
			.quoting(named(json!({"tasks": tasks})))
			.offering(offered(tools)),
			Self::PlaybookReasonsOwed { keys, tools } => AgentNotice::new(
				agent_code!("playbook_reasons_owed"),
				statement!(
					"The answer is held: Playbook Tasks are still pending. It is released when they are started, or when task_plan_apply records, with the current revision, empty operations and a departure_reasons object, 1 to 500 characters for each Task left out. They are named here."
				),
			)
			.quoting(named(json!({"tasks": keys})))
			.offering(offered(tools)),
			Self::NothingAwaited => AgentNotice::new(
				agent_code!("nothing_awaited"),
				statement!(
					"The wait ended: nothing this Run waited for is still out. What came back is in the context."
				),
			),
			Self::ConductorRefused { findings } => AgentNotice::new(
				agent_code!("conductor_turn_end_refused"),
				statement!(
					"The turn is held: the Card still needs the Conductor. It is released when the findings quoted here are settled."
				),
			)
			.quoting(Quote::new(QuoteAuthor::Node, findings)),
			Self::NotYetMet { source, reason } => AgentNotice::new(
				agent_code!("goal_not_yet_met"),
				statement!(
					"The answer is held: the Goal is not yet met. It is released when the Goal is met, or when an answer names a blocker outside this Run's control. A progress report alone does not release it. The judgment is quoted here."
				),
			)
			.quoting(named(json!({"judged_by": source})))
			.quoting(Quote::new(QuoteAuthor::Service, reason)),
			Self::IndependentReadingHeld => AgentNotice::new(
				agent_code!("independent_reading_held"),
				statement!(
					"Independent first reading is active, so normal completion is disabled until every required reader has committed every page. file_read with representation page_image shows a page; work_return with independent_reading set to its source and page commits a reading."
				),
			),
			Self::CitationsNotReceived { invalid } => AgentNotice::new(
				agent_code!("citations_not_received"),
				statement!(
					"The answer is held: it cites evidence this Run never received, named here. An answer that cites only received evidence is published. A second invalid answer to the same input is withheld."
				),
			)
			.quoting(named(json!({"invalid": invalid}))),
			Self::TasksUnassigned { tasks } => AgentNotice::new(
				agent_code!("tasks_unassigned"),
				statement!(
					"The answer is held: the subtasks named here have nobody to run them. task_delegate hands a subtask over. A second final answer records those this Run created as abandoned; its readers learn of that from the answer only if it says so."
				),
			)
			.quoting(named(json!({"tasks": tasks
				.iter()
				.map(|task| json!({"id": task.id, "title": task.title}))
				.collect::<Vec<_>>()}))),
			Self::FoldVerificationFailed { details } => AgentNotice::new(
				agent_code!("fold_verification_failed"),
				statement!(
					"The completion is held: serial Fold Verification failed against the target layer. All Task Layer files remain intact; reconcile the deliverables against the updated base and try again. Failure details are quoted here."
				),
			)
			.quoting(Quote::new(QuoteAuthor::Service, details)),
			Self::CompletionReviewChangesRequested { feedback } => AgentNotice::new(
				agent_code!("completion_review_changes_requested"),
				statement!(
					"The completion was returned from Completion Review with requested changes. All Task Layer files remain intact; address the feedback quoted here."
				),
			)
			.quoting(Quote::new(QuoteAuthor::Person, feedback)),
		}
	}
}
