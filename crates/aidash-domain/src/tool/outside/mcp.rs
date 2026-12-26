//! Why a request an MCP server made during a call, or the call's continuation, could not be
//! completed (#2199). The server is answered with the [`McpFailure::wire`] texts; inside Aidash
//! the cause travels as the variant.

use crate::agent_result::{Explain, Explanation, SameCall};
use crate::{agent_code, statement};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpFailure {
	InputOverlap,
	InputClosed,
	InputDenied,
	InputIncomplete,
	InputInvalid,
	InputUnsupported,
	InputStale,
	TasksUnsupported,
	ContinuationLimit,
	CallOverlap,
	SamplingInvalid,
	SamplingTargetInvalid,
	SamplingExpired,
	SamplingRefused,
	SamplingOutcomeUnknown,
	SamplingCancelled,
	SamplingFailed,
	ElicitationInvalid,
	ElicitationUrlUnsupported,
	ElicitationAnswerInvalid,
	InferenceJournalUnavailable,
}

impl McpFailure {
	/// The name of the cause on the wire to the server and in the `mcp.input_failed` event.
	pub fn wire(self) -> &'static str {
		match self {
			Self::InputOverlap => "MCP_INPUT_OVERLAP",
			Self::InputClosed => "MCP_INPUT_CLOSED",
			Self::InputDenied => "MCP_INPUT_DENIED",
			Self::InputIncomplete => "MCP_INPUT_INCOMPLETE",
			Self::InputInvalid => "MCP_INPUT_INVALID",
			Self::InputUnsupported => "MCP_INPUT_UNSUPPORTED",
			Self::InputStale => "MCP_INPUT_STALE",
			Self::TasksUnsupported => "MCP_TASKS_UNSUPPORTED",
			Self::ContinuationLimit => "MCP_CONTINUATION_LIMIT",
			Self::CallOverlap => "MCP_CALL_OVERLAP",
			Self::SamplingInvalid => "MCP_SAMPLING_INVALID",
			Self::SamplingTargetInvalid => "MCP_SAMPLING_TARGET_INVALID",
			Self::SamplingExpired => "MCP_SAMPLING_EXPIRED",
			Self::SamplingRefused => "MCP_SAMPLING_REFUSED",
			Self::SamplingOutcomeUnknown => "MCP_SAMPLING_OUTCOME_UNKNOWN",
			Self::SamplingCancelled => "MCP_SAMPLING_CANCELLED",
			Self::SamplingFailed => "MCP_SAMPLING_FAILED",
			Self::ElicitationInvalid => "MCP_ELICITATION_INVALID",
			Self::ElicitationUrlUnsupported => "MCP_ELICITATION_URL_UNSUPPORTED",
			Self::ElicitationAnswerInvalid => "MCP_ELICITATION_ANSWER_INVALID",
			Self::InferenceJournalUnavailable => "MCP_INFERENCE_JOURNAL_UNAVAILABLE",
		}
	}

	/// The error of a request that could not be completed.
	pub fn error(self) -> crate::Error {
		super::OutsideRefusal::Mcp(self).error()
	}

	/// The cause `error` carries, if it is one of these.
	pub fn of(error: &crate::Error) -> Option<Self> {
		if let Some(super::OutsideRefusal::Mcp(failure)) = super::OutsideRefusal::of(error) {
			Some(*failure)
		} else {
			None
		}
	}
}

impl Explain for McpFailure {
	fn explain(&self) -> Explanation {
		let (code, message) = match self {
			Self::InputOverlap => (
				agent_code!("mcp_input_overlap"),
				statement!("The MCP server asked for an input while another one was still open."),
			),
			Self::InputClosed => (
				agent_code!("mcp_input_closed"),
				statement!(
					"The call ended before the input the MCP server asked for was delivered."
				),
			),
			Self::InputDenied => (
				agent_code!("mcp_input_denied"),
				statement!("A request for input from the MCP server was not granted."),
			),
			Self::InputIncomplete => (
				agent_code!("mcp_input_incomplete"),
				statement!("The MCP server's requests for input were not all answered."),
			),
			Self::InputInvalid => (
				agent_code!("mcp_input_invalid"),
				statement!("The MCP server's request for input was not valid."),
			),
			Self::InputUnsupported => (
				agent_code!("mcp_input_unsupported"),
				statement!("The MCP server asked for a kind of input that Aidash does not give."),
			),
			Self::InputStale => (
				agent_code!("mcp_input_stale"),
				statement!("An answer arrived for a request for input that was no longer open."),
			),
			Self::TasksUnsupported => (
				agent_code!("mcp_tasks_unsupported"),
				statement!("The MCP server answered with a task, which Aidash does not support."),
			),
			Self::ContinuationLimit => (
				agent_code!("mcp_continuation_limit"),
				statement!("The MCP server asked for input more times than one call allows."),
			),
			Self::CallOverlap => (
				agent_code!("mcp_call_overlap"),
				statement!("Another call to the MCP server was still open."),
			),
			Self::SamplingInvalid => (
				agent_code!("mcp_sampling_invalid"),
				statement!("The MCP server's sampling request was not valid."),
			),
			Self::SamplingTargetInvalid => (
				agent_code!("mcp_sampling_target_invalid"),
				statement!("Sampling is given to the MCP servers of Agent Plugins only."),
			),
			Self::SamplingExpired => (
				agent_code!("mcp_sampling_expired"),
				statement!("The approval for the MCP server's sampling request expired."),
			),
			Self::SamplingRefused => (
				agent_code!("mcp_sampling_refused"),
				statement!("The MCP server's sampling request was refused."),
			),
			Self::SamplingOutcomeUnknown => (
				agent_code!("mcp_sampling_outcome_unknown"),
				statement!("Whether the model call for the MCP server's sampling ran is unknown."),
			),
			Self::SamplingCancelled => (
				agent_code!("mcp_sampling_cancelled"),
				statement!("The model call for the MCP server's sampling was interrupted."),
			),
			Self::SamplingFailed => (
				agent_code!("mcp_sampling_failed"),
				statement!("The model call for the MCP server's sampling request failed."),
			),
			Self::ElicitationInvalid => (
				agent_code!("mcp_elicitation_invalid"),
				statement!("The MCP server's request for a person's answer was not valid."),
			),
			Self::ElicitationUrlUnsupported => (
				agent_code!("mcp_elicitation_url_unsupported"),
				statement!(
					"The MCP server asked for a person to open a URL, which Aidash does not support."
				),
			),
			Self::ElicitationAnswerInvalid => (
				agent_code!("mcp_elicitation_answer_invalid"),
				statement!("The answer did not match the form the MCP server asked for."),
			),
			Self::InferenceJournalUnavailable => (
				agent_code!("mcp_inference_journal_unavailable"),
				statement!("Sampling for the MCP server is not available here."),
			),
		};
		Explanation::new(code, message, SameCall::Unknown)
	}
}
