//! What Aidash says on a Completion Message, apart from the Agent's own words (ADR 0258).

use super::super::{AgentNotice, Notify, Quote, QuoteAuthor, named};
use super::PodNotice;
use crate::{agent_code, statement};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;

/// One entry of a Completion Message's report. Only the Home writes a report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "report", rename_all = "snake_case")]
pub enum CompletionNotice {
	/// The reason is the Agent's own.
	CouldNot {
		reason: String,
	},
	/// Why Aidash itself ended the Task as failed.
	EndedFailed {
		reason: String,
	},
	/// Subtasks nobody was given, abandoned during the Run.
	Abandoned {
		titles: Vec<String>,
		more: usize,
	},
	GitignoreUnreadable {
		error: String,
	},
	FoldLimit,
	LayerDiscarded,
	LayerVanished,
	/// The Layer was cleared or wiped before its Fold ran.
	LayerCleared,
	CheckpointUnreadable {
		error: String,
	},
	/// Paths of the Task's own files that the Fold did not publish, each with its reason.
	Conflicts {
		conflicts: Vec<String>,
	},
	/// What the Fold says in the words it also gives a Stint.
	Files(PodNotice),
}

impl Notify for CompletionNotice {
	fn notice(&self) -> AgentNotice {
		match self {
			Self::CouldNot { reason } => AgentNotice::new(
				agent_code!("task_could_not"),
				statement!(
					"The Agent declared that it could not complete the Task, for the reason quoted here."
				),
			)
			.quoting(Quote::new(QuoteAuthor::Agent, reason)),
			Self::EndedFailed { reason } => AgentNotice::new(
				agent_code!("task_ended_failed"),
				statement!("Aidash ended the Task as failed, for the reason quoted here."),
			)
			.quoting(Quote::new(QuoteAuthor::Node, reason)),
			Self::Abandoned { titles, more } => AgentNotice::new(
				agent_code!("subtasks_abandoned"),
				statement!(
					"Nobody was given the subtasks named here, so they were abandoned during this Run. {more} more are not named.",
					more = *more
				),
			)
			.quoting(named(json!({"subtasks": titles}))),
			Self::GitignoreUnreadable { error } => AgentNotice::new(
				agent_code!("task_layer_gitignore"),
				statement!(
					"The Task Layer was retained because .gitignore could not be evaluated; the error is quoted here."
				),
			)
			.quoting(Quote::new(QuoteAuthor::Node, error)),
			Self::FoldLimit => AgentNotice::new(
				agent_code!("fold_limit"),
				statement!(
					"The Task Layer Fold exceeded 2 GiB or 50,000 files, so none of its changes were folded. The Drive and the Shared Directory have no such limit."
				),
			),
			Self::LayerDiscarded => AgentNotice::new(
				agent_code!("task_layer_discarded"),
				statement!(
					"The Task Layer was discarded before it could be saved, so its changes were not folded."
				),
			),
			Self::LayerVanished => AgentNotice::new(
				agent_code!("task_layer_lost"),
				statement!(
					"The volume of the Task Layer vanished before it could be saved, so its changes were not folded."
				),
			),
			Self::LayerCleared => AgentNotice::new(
				agent_code!("task_layer_removed"),
				statement!(
					"The Task Layer was removed: its changes were not folded because it was cleared first."
				),
			),
			Self::CheckpointUnreadable { error } => AgentNotice::new(
				agent_code!("task_layer_checkpoint"),
				statement!(
					"The Task Layer was retained: its changes were not folded because its saved checkpoint cannot be read. The error is quoted here."
				),
			)
			.quoting(Quote::new(QuoteAuthor::Node, error)),
			Self::Conflicts { conflicts } => AgentNotice::new(
				agent_code!("fold_conflicts"),
				statement!(
					"The files of this Task were Folded except for the conflicting paths named here."
				),
			)
			.quoting(named(json!({"conflicts": conflicts}))),
			Self::Files(notice) => notice.notice(),
		}
	}
}
