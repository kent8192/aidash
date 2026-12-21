//! Admission and context-budget rules, independent of persistence.
use crate::apps::execution::serializers::run_inputs::RunInput;
use crate::{Error, Result};
use serde_json::json;
use uuid::Uuid;

pub(crate) fn input_size(sender: &str, content: &str) -> usize {
	// Match the conservative byte estimate of the JSON provider context.
	serde_json::to_string(&json!({"seq":i64::MAX,"sender":sender,"content":content}))
		.map_or(usize::MAX, |value| crate::context::estimated_tokens(&value))
}

pub(crate) fn reference_size(sender: &str, message: Uuid) -> usize {
	serde_json::to_string(&json!({"seq":i64::MAX,"sender":sender,"record":{"kind":"message","id":message},"requires_thread_read":true}))
		.map_or(usize::MAX, |value| crate::context::estimated_tokens(&value))
}

pub(crate) fn context_size(input: &RunInput) -> usize {
	if input.reference_only {
		input
			.message_id
			.map_or(usize::MAX, |id| reference_size(&input.sender, id))
	} else {
		input_size(&input.sender, &input.content)
	}
}

pub(crate) fn closing(run: &crate::domain::Run) -> bool {
	use crate::domain::{RunControl, RunState};
	run.phase().is_terminal()
		|| run.control == RunControl::Cancelled
		|| matches!(&run.state, RunState::ToolCall(state) if state.finalizing)
		|| run.state.failure_delivery()
		// Its end is already decided; the Card Writer writes it (#1847).
		|| run.causes.current_wait.as_ref().is_some_and(|wait| {
			wait.kind == aidash_domain::run_state::WaitKind::Settle
		})
}

pub(crate) fn require_admission(
	run: &crate::domain::Run,
	task_terminal: bool,
	ledger_ready: bool,
	leased: bool,
) -> Result<()> {
	if task_terminal || closing(run) {
		return Err(Error::Conflict(
			"run message was not accepted because the run is completing or terminal".into(),
		));
	}
	if !ledger_ready && leased {
		return Err(Error::Conflict(
			"run is leased by a worker without input ledger fencing".into(),
		));
	}
	Ok(())
}

/// Highest input sequence covered by both a committed run-message summary and
/// the Run's observed input frontier.
pub(crate) fn summarized_input_frontier(run: &crate::domain::Run) -> i64 {
	if run.context.run_message_summary.trim().is_empty()
		|| run.context.run_message_summary_seq <= 0
		|| run.observed_input_seq <= 0
	{
		return 0;
	}
	run.context
		.run_message_summary_seq
		.min(run.observed_input_seq)
}

#[cfg(test)]
mod tests {
	use super::summarized_input_frontier;
	use rstest::rstest;
	use uuid::Uuid;

	fn run_with_frontiers(
		summary: &str,
		summary_seq: i64,
		observed_seq: i64,
	) -> crate::domain::Run {
		let context = crate::context::Context {
			run_message_summary: summary.to_owned(),
			run_message_summary_seq: summary_seq,
			..Default::default()
		};
		crate::domain::Run {
			id: Uuid::new_v4(),
			task_id: Uuid::new_v4(),
			thread_id: Uuid::new_v4(),
			node: aidash_domain::nodes::NodeName::derived("acme"),
			home_node: "aidash://home/acme".into(),
			agent_id: "fixture".into(),
			agent_version: "1.0.0".into(),
			state_version: Default::default(),
			state: Default::default(),
			recovery: Default::default(),
			control: crate::domain::RunControl::Active,
			control_revision: 0,
			control_source: Default::default(),
			context,
			step: 0,
			revision: 0,
			observed_input_seq: observed_seq,
			ledger_worker_ready: true,
			causes: Default::default(),
			lease_owner: None,
			updated_at: chrono::Utc::now(),
		}
	}

	#[rstest]
	#[case::empty_summary("", 10, 10, 0)]
	#[case::whitespace_summary("   \n\t", 10, 10, 0)]
	#[case::observed_but_unsummarized("Committed summary", 0, 10, 0)]
	#[case::summarized_but_unobserved("Committed summary", 10, 0, 0)]
	#[case::observed_ahead_of_summary("Committed summary", 5, 10, 5)]
	#[case::summary_ahead_of_observed("Committed summary", 10, 6, 6)]
	#[case::both_cover_latest("Committed summary", 185, 185, 185)]
	fn summarized_input_frontier_requires_committed_summary_and_observed_frontier(
		#[case] summary: &str,
		#[case] summary_seq: i64,
		#[case] observed_seq: i64,
		#[case] expected: i64,
	) {
		let run = run_with_frontiers(summary, summary_seq, observed_seq);
		assert_eq!(summarized_input_frontier(&run), expected);
	}
}
