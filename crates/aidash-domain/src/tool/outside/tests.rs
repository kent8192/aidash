use super::mcp::McpFailure;
use super::outbound::{self, Outbound};
use super::{Ended, OutsideRefusal};
use crate::agent_result::{AgentResult, AgentStatus, Explain};
use crate::tool::ReceiptRefusal;
use rstest::rstest;
use serde_json::{Value, json};

fn words() -> String {
	"w".into()
}

/// Every variant has a row here: a receipt the reader cannot read back would be `None` and
/// fall to a general code without a sound.
#[rstest]
#[case(OutsideRefusal::Arguments { words: words() }, "tool_arguments_refused",
	"The arguments were refused before anything was sent; the reason is quoted here.")]
#[case(
	OutsideRefusal::ArgumentsNotObject,
	"tool_arguments_not_object",
	"The tool's arguments have to be a JSON object."
)]
#[case(
	OutsideRefusal::UrlInvalid,
	"tool_url_invalid",
	"The URL is not a valid URL with a host."
)]
#[case(
	OutsideRefusal::UrlNotAllowed,
	"tool_url_not_allowed",
	"The URL is outside the public HTTPS hosts this tool is configured for."
)]
#[case(
	OutsideRefusal::EndpointInvalid,
	"tool_endpoint_invalid",
	"The tool's configured endpoint is not a valid URL."
)]
#[case(
	OutsideRefusal::TransportUnconfigured,
	"tool_transport_unconfigured",
	"The tool's configuration has no external transport."
)]
#[case(
	OutsideRefusal::HeaderInvalid,
	"tool_header_invalid",
	"A header configured for the tool's server is not a valid HTTP header. Nothing was sent."
)]
#[case(
	OutsideRefusal::NoLongerReadOnly,
	"tool_no_longer_read_only",
	"The MCP tool no longer declares a read-only operation, so it was not called."
)]
#[case(
	OutsideRefusal::OutboundPolicy,
	"outbound_policy",
	"The deployment's outbound policy refused this destination."
)]
#[case(OutsideRefusal::ConnectionRequired { resource: None }, "connection_required",
	"The call needs a connection that is not in place. A person can make it.")]
#[case(
	OutsideRefusal::ConnectionAmbiguous,
	"connection_ambiguous",
	"Several Connections of this Workspace cover the call, and the tool names none of them. A person can name one."
)]
#[case(OutsideRefusal::OauthConnectionUnusable { resource: words() }, "oauth_connection_unusable",
	"The OAuth Connection this tool uses cannot be used, and nothing was sent. A person can reconnect it.")]
#[case(
	OutsideRefusal::SecretRejected,
	"secret_rejected",
	"The server refused the configured secret. Nothing was executed."
)]
#[case(OutsideRefusal::SecretUnavailable { hint: None }, "secret_unavailable",
	"The secret this call needs is missing, deleted or not permitted to reach the tool's host. Nothing was sent.")]
#[case(OutsideRefusal::ConnectionUnavailable { resource: None }, "connection_unavailable",
	"The connection for this call could not be read, so nothing was sent.")]
#[case(OutsideRefusal::ListingFailed { cause: words() }, "tool_listing_failed",
	"The server's tools could not be listed.")]
#[case(OutsideRefusal::ServiceStatus { status: 404, body: None, change_may_have_started: false },
	"tool_http_status", "The tool's service answered with HTTP status 404.")]
#[case(OutsideRefusal::ServiceStatus { status: 500, body: Some(words()), change_may_have_started: true },
	"tool_http_status", "The tool's service answered with HTTP status 500. The change may have started.")]
#[case(OutsideRefusal::ProtocolError { words: words() }, "tool_protocol_error",
	"The MCP server answered with an error, which is quoted here.")]
#[case(
	OutsideRefusal::ResponseTooLarge,
	"tool_response_too_large",
	"The response was larger than 256 KB, so it was not read."
)]
#[case(
	OutsideRefusal::StdioGroupNotCallable,
	"mcp_stdio_group_not_callable",
	"mcp_stdio has no call of its own. Each stdio server's tools are called by their own names."
)]
#[case(OutsideRefusal::CapabilityChanged { tool: words() }, "mcp_capability_changed",
	"The MCP server no longer offers this tool as the Run pinned it, so it was not called.")]
#[case(OutsideRefusal::StdioRequestInvalid { words: words() }, "mcp_request_invalid",
	"The request was not a valid MCP request and was not sent; the reason is quoted here.")]
#[case(
	OutsideRefusal::Mcp(McpFailure::InputInvalid),
	"mcp_input_invalid",
	"The MCP server's request for input was not valid."
)]
#[case(
	OutsideRefusal::WebMethodInvalid,
	"web_request_invalid_method",
	"The method is not an HTTP method. Nothing was sent."
)]
#[case(
	OutsideRefusal::WebUrlInvalid,
	"web_request_invalid_url",
	"The URL could not be read. Nothing was sent."
)]
#[case(
	OutsideRefusal::WebRedirectLoop,
	"web_request_redirect_loop",
	"The server's redirects led back to an address already requested. Requests were sent before that."
)]
#[case(
	OutsideRefusal::WebTooManyRedirects,
	"web_request_too_many_redirects",
	"The server redirected more times than a Web request follows. Requests were sent before that."
)]
#[case(
	OutsideRefusal::WebRedirectInvalid,
	"web_request_invalid_redirect",
	"The server answered with a redirect whose address could not be read. The request was sent."
)]
#[case(
	OutsideRefusal::WebStorageExceeded,
	"web_request_storage_exceeded",
	"The response exceeds the Workspace's remaining storage, so it was not kept. The request was sent."
)]
#[case(
	OutsideRefusal::WebResponseNotKept { words: words() },
	"web_request_response_not_kept",
	"The response was not kept; the reason is quoted here. The request was sent."
)]
#[case(
	OutsideRefusal::OutboundUrlRefused,
	"outbound_url_refused",
	"Outbound access takes an HTTPS URL without credentials on port 443. Nothing was sent."
)]
#[case(
	OutsideRefusal::OutboundOriginDenied,
	"outbound_origin_denied",
	"The URL's origin is not one that outbound access is configured for. Nothing was sent."
)]
#[case(OutsideRefusal::ScriptNotStarted { words: words() }, "script_not_started",
	"The script did not start; the reason is quoted here.")]
#[case(OutsideRefusal::ScriptEndUnknown { words: words(), read_only: true }, "script_end_unknown",
	"How the script ended is not known. It only reads, so it can be called again.")]
#[case(OutsideRefusal::ScriptEndUnknown { words: words(), read_only: false }, "script_end_unknown",
	"How the script ended is not known, and it may have changed something.")]
fn every_refusal_keeps_its_code_and_text_through_a_receipt(
	#[case] refusal: OutsideRefusal,
	#[case] code: &str,
	#[case] message: &str,
) {
	for (ended, status) in [
		(
			Ended::Refused,
			if refusal.outage() {
				AgentStatus::Failed
			} else {
				AgentStatus::Rejected
			},
		),
		(Ended::Failed, AgentStatus::Failed),
		(Ended::Uncertain, AgentStatus::Uncertain),
	] {
		let receipt = refusal.clone().receipt(ended);
		let result = ReceiptRefusal::result(&receipt).expect("a named refusal is read back");

		assert_eq!(result.status(), status);
		let explanation = result.explanation().unwrap();
		assert_eq!(explanation.code().as_str(), code);
		assert_eq!(explanation.message().as_str(), message);
	}
}

#[rstest]
#[case::connection_store(OutsideRefusal::ConnectionUnavailable { resource: None }, AgentStatus::Failed)]
#[case::listing(OutsideRefusal::ListingFailed { cause: words() }, AgentStatus::Failed)]
#[case::secret(OutsideRefusal::SecretUnavailable { hint: None }, AgentStatus::Rejected)]
fn an_outage_before_the_send_is_a_failure_that_ran_nothing(
	#[case] refusal: OutsideRefusal,
	#[case] status: AgentStatus,
) {
	let from_receipt = ReceiptRefusal::result(&refusal.clone().receipt(Ended::Refused)).unwrap();
	let from_error = ReceiptRefusal::Outside(refusal).nothing_ran();

	assert_eq!(from_receipt, from_error);
	assert_eq!(from_error.status(), status);
	let value = serde_json::to_value(&from_error).unwrap();
	assert_eq!(value["error"]["may_have_run"], false);
	assert_eq!(
		from_error.repeat_code().is_none(),
		status == AgentStatus::Failed
	);
}

#[rstest]
fn a_refusal_raised_as_an_error_is_found_again() {
	let error = OutsideRefusal::ArgumentsNotObject.error();

	assert_eq!(
		OutsideRefusal::of(&error),
		Some(&OutsideRefusal::ArgumentsNotObject)
	);
	assert_eq!(McpFailure::of(&error), None);
	assert_eq!(
		McpFailure::of(&McpFailure::CallOverlap.error()),
		Some(McpFailure::CallOverlap)
	);
}

#[rstest]
#[case(
	McpFailure::InputOverlap,
	"MCP_INPUT_OVERLAP",
	"mcp_input_overlap",
	"The MCP server asked for an input while another one was still open."
)]
#[case(
	McpFailure::InputClosed,
	"MCP_INPUT_CLOSED",
	"mcp_input_closed",
	"The call ended before the input the MCP server asked for was delivered."
)]
#[case(
	McpFailure::InputDenied,
	"MCP_INPUT_DENIED",
	"mcp_input_denied",
	"A request for input from the MCP server was not granted."
)]
#[case(
	McpFailure::InputIncomplete,
	"MCP_INPUT_INCOMPLETE",
	"mcp_input_incomplete",
	"The MCP server's requests for input were not all answered."
)]
#[case(
	McpFailure::InputInvalid,
	"MCP_INPUT_INVALID",
	"mcp_input_invalid",
	"The MCP server's request for input was not valid."
)]
#[case(
	McpFailure::InputUnsupported,
	"MCP_INPUT_UNSUPPORTED",
	"mcp_input_unsupported",
	"The MCP server asked for a kind of input that Aidash does not give."
)]
#[case(
	McpFailure::InputStale,
	"MCP_INPUT_STALE",
	"mcp_input_stale",
	"An answer arrived for a request for input that was no longer open."
)]
#[case(
	McpFailure::TasksUnsupported,
	"MCP_TASKS_UNSUPPORTED",
	"mcp_tasks_unsupported",
	"The MCP server answered with a task, which Aidash does not support."
)]
#[case(
	McpFailure::ContinuationLimit,
	"MCP_CONTINUATION_LIMIT",
	"mcp_continuation_limit",
	"The MCP server asked for input more times than one call allows."
)]
#[case(
	McpFailure::CallOverlap,
	"MCP_CALL_OVERLAP",
	"mcp_call_overlap",
	"Another call to the MCP server was still open."
)]
#[case(
	McpFailure::SamplingInvalid,
	"MCP_SAMPLING_INVALID",
	"mcp_sampling_invalid",
	"The MCP server's sampling request was not valid."
)]
#[case(
	McpFailure::SamplingTargetInvalid,
	"MCP_SAMPLING_TARGET_INVALID",
	"mcp_sampling_target_invalid",
	"Sampling is given to the MCP servers of Agent Plugins only."
)]
#[case(
	McpFailure::SamplingExpired,
	"MCP_SAMPLING_EXPIRED",
	"mcp_sampling_expired",
	"Nobody answered the MCP server's sampling request in time."
)]
#[case(
	McpFailure::SamplingRefused,
	"MCP_SAMPLING_REFUSED",
	"mcp_sampling_refused",
	"The MCP server's sampling request was refused."
)]
#[case(
	McpFailure::SamplingOutcomeUnknown,
	"MCP_SAMPLING_OUTCOME_UNKNOWN",
	"mcp_sampling_outcome_unknown",
	"Whether the model call for the MCP server's sampling ran is unknown."
)]
#[case(
	McpFailure::SamplingCancelled,
	"MCP_SAMPLING_CANCELLED",
	"mcp_sampling_cancelled",
	"The model call for the MCP server's sampling was interrupted."
)]
#[case(
	McpFailure::SamplingFailed,
	"MCP_SAMPLING_FAILED",
	"mcp_sampling_failed",
	"The model call for the MCP server's sampling request failed."
)]
#[case(
	McpFailure::ElicitationInvalid,
	"MCP_ELICITATION_INVALID",
	"mcp_elicitation_invalid",
	"The MCP server's request for a person's answer was not valid."
)]
#[case(
	McpFailure::ElicitationUrlUnsupported,
	"MCP_ELICITATION_URL_UNSUPPORTED",
	"mcp_elicitation_url_unsupported",
	"The MCP server asked for a person to open a URL, which Aidash does not support."
)]
#[case(
	McpFailure::ElicitationAnswerInvalid,
	"MCP_ELICITATION_ANSWER_INVALID",
	"mcp_elicitation_answer_invalid",
	"The answer did not match the form the MCP server asked for."
)]
#[case(
	McpFailure::InferenceJournalUnavailable,
	"MCP_INFERENCE_JOURNAL_UNAVAILABLE",
	"mcp_inference_journal_unavailable",
	"Sampling for the MCP server is not available here."
)]
fn an_mcp_failure_keeps_its_wire_name_code_and_text(
	#[case] value: McpFailure,
	#[case] wire: &str,
	#[case] code: &str,
	#[case] message: &str,
) {
	assert_eq!(value.wire(), wire);
	let explanation = value.explain();
	assert_eq!(explanation.code().as_str(), code);
	assert_eq!(explanation.message().as_str(), message);
}

#[rstest]
#[case("running")]
#[case("completed")]
fn an_outbound_read_that_runs_or_completed_is_done(#[case] status: &str) {
	let receipt = json!({"status": status, "operation_id": "o"});

	assert_eq!(
		outbound::result(receipt.clone()),
		AgentResult::Done { data: receipt }
	);
}

#[rstest]
#[case::refused(json!({"status":"blocked","error":"no"}), AgentStatus::Rejected, "outbound_refused")]
#[case::attempted(
	json!({"status":"blocked","error":"no","effects_may_have_occurred":true}),
	AgentStatus::Uncertain,
	"outbound_refused"
)]
#[case::too_large(
	json!({"status":"uncertain","error":{"code":outbound::code::RESPONSE_LIMIT}}),
	AgentStatus::Failed,
	"outbound_response_limit"
)]
#[case::stopped(
	json!({"status":"uncertain","error":{"code":outbound::code::STOPPED}}),
	AgentStatus::Uncertain,
	"outbound_stopped"
)]
#[case::unknown(json!({"status":"something_new"}), AgentStatus::Uncertain, "outbound_outcome_unknown")]
fn an_outbound_record_that_fetched_nothing_says_why(
	#[case] receipt: Value,
	#[case] status: AgentStatus,
	#[case] code: &str,
) {
	let result = outbound::result(receipt);

	assert_eq!(result.status(), status);
	assert_eq!(result.explanation().unwrap().code().as_str(), code);
}

#[rstest]
#[case(
	Outbound::Refused,
	"outbound_refused",
	"This outbound read was refused; the reason is quoted here."
)]
#[case(
	Outbound::EffectUnknown,
	"outbound_effect_unknown",
	"Whether the fetch happened is unknown."
)]
#[case(
	Outbound::ResponseLimit,
	"outbound_response_limit",
	"The response was larger than the limit, so it was not kept."
)]
#[case(
	Outbound::Stopped,
	"outbound_stopped",
	"The fetch stopped before it finished."
)]
#[case(
	Outbound::AuthorityWithdrawn,
	"outbound_authority_withdrawn",
	"The authority for the fetch was withdrawn before it finished."
)]
#[case(
	Outbound::Unknown,
	"outbound_outcome_unknown",
	"The outcome of this outbound read is unknown; its record is quoted here."
)]
fn an_unfetched_outbound_read_keeps_its_code_and_text(
	#[case] value: Outbound,
	#[case] code: &str,
	#[case] message: &str,
) {
	let explanation = value.explain();
	assert_eq!(explanation.code().as_str(), code);
	assert_eq!(explanation.message().as_str(), message);
}
