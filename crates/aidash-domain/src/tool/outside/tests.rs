use super::external_agent::{self, Admission};
use super::mcp::McpFailure;
use super::{Ended, OutsideRefusal, outbound};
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
	OutsideRefusal::NativeToolUnknown,
	"native_tool_unknown",
	"The tool's configuration names a native operation that Aidash does not have."
)]
#[case(
	OutsideRefusal::NativeProviderUnavailable,
	"native_provider_unavailable",
	"This Node does not offer the provider this tool uses."
)]
#[case(
	OutsideRefusal::NoLongerReadOnly,
	"tool_no_longer_read_only",
	"The preinstalled MCP tool no longer declares a read-only operation, so it was not called."
)]
#[case(
	OutsideRefusal::OutboundPolicy,
	"outbound_policy",
	"The deployment's outbound policy refused this destination."
)]
#[case(OutsideRefusal::ConnectionRequired { resource: None }, "connection_required",
	"The call needs a connection that is not in place. A person can make it.")]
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
#[case(
	OutsideRefusal::RemoteConnectionRefused,
	"connection_remote_refused",
	"The MCP server asked for input during the call, which a call through another Node's connection cannot answer. The call did not complete."
)]
#[case(
	OutsideRefusal::RemoteConnectionFailed,
	"connection_remote_failed",
	"The call through another Node's connection failed there. No detail crosses Nodes."
)]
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
	OutsideRefusal::StdioNotApproved,
	"mcp_stdio_not_approved",
	"The Tenant does not approve the mcp_stdio group, so the call was not sent."
)]
#[case(
	OutsideRefusal::StdioGroupNotCallable,
	"mcp_stdio_group_not_callable",
	"mcp_stdio only carries the Tenant's approval and has no call of its own. Each stdio server's tools are called by their own names."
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
	"The response exceeds the Tenant's remaining storage, so it was not kept. The request was sent."
)]
#[case(
	OutsideRefusal::WebOutputAreaChanged,
	"web_request_output_area_changed",
	"The Run's output area changed during the request, so the response was not kept. The request was sent."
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
#[case(
	OutsideRefusal::ExternalAgent(Admission::DirectionRequired),
	"external_agent_direction_required",
	"External Agent delegation needs an explicit direction from the requester or an Agent Instruction for the selected harness. No job was started."
)]
fn every_refusal_keeps_its_code_and_text_through_a_receipt(
	#[case] refusal: OutsideRefusal,
	#[case] code: &str,
	#[case] message: &str,
) {
	for (ended, status) in [
		(Ended::Refused, AgentStatus::Rejected),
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
#[case(McpFailure::InputOverlap, "MCP_INPUT_OVERLAP", "mcp_input_overlap")]
#[case(McpFailure::InputClosed, "MCP_INPUT_CLOSED", "mcp_input_closed")]
#[case(McpFailure::InputDenied, "MCP_INPUT_DENIED", "mcp_input_denied")]
#[case(
	McpFailure::InputIncomplete,
	"MCP_INPUT_INCOMPLETE",
	"mcp_input_incomplete"
)]
#[case(McpFailure::InputInvalid, "MCP_INPUT_INVALID", "mcp_input_invalid")]
#[case(
	McpFailure::InputUnsupported,
	"MCP_INPUT_UNSUPPORTED",
	"mcp_input_unsupported"
)]
#[case(McpFailure::InputStale, "MCP_INPUT_STALE", "mcp_input_stale")]
#[case(
	McpFailure::TasksUnsupported,
	"MCP_TASKS_UNSUPPORTED",
	"mcp_tasks_unsupported"
)]
#[case(
	McpFailure::ContinuationLimit,
	"MCP_CONTINUATION_LIMIT",
	"mcp_continuation_limit"
)]
#[case(McpFailure::CallOverlap, "MCP_CALL_OVERLAP", "mcp_call_overlap")]
#[case(
	McpFailure::SamplingInvalid,
	"MCP_SAMPLING_INVALID",
	"mcp_sampling_invalid"
)]
#[case(
	McpFailure::SamplingTargetInvalid,
	"MCP_SAMPLING_TARGET_INVALID",
	"mcp_sampling_target_invalid"
)]
#[case(
	McpFailure::SamplingExpired,
	"MCP_SAMPLING_EXPIRED",
	"mcp_sampling_expired"
)]
#[case(
	McpFailure::SamplingRefused,
	"MCP_SAMPLING_REFUSED",
	"mcp_sampling_refused"
)]
#[case(
	McpFailure::SamplingOutcomeUnknown,
	"MCP_SAMPLING_OUTCOME_UNKNOWN",
	"mcp_sampling_outcome_unknown"
)]
#[case(
	McpFailure::SamplingCancelled,
	"MCP_SAMPLING_CANCELLED",
	"mcp_sampling_cancelled"
)]
#[case(
	McpFailure::SamplingFailed,
	"MCP_SAMPLING_FAILED",
	"mcp_sampling_failed"
)]
#[case(
	McpFailure::ElicitationInvalid,
	"MCP_ELICITATION_INVALID",
	"mcp_elicitation_invalid"
)]
#[case(
	McpFailure::ElicitationUrlUnsupported,
	"MCP_ELICITATION_URL_UNSUPPORTED",
	"mcp_elicitation_url_unsupported"
)]
#[case(
	McpFailure::ElicitationAnswerInvalid,
	"MCP_ELICITATION_ANSWER_INVALID",
	"mcp_elicitation_answer_invalid"
)]
#[case(
	McpFailure::InferenceJournalUnavailable,
	"MCP_INFERENCE_JOURNAL_UNAVAILABLE",
	"mcp_inference_journal_unavailable"
)]
fn an_mcp_failure_keeps_its_wire_name_and_code(
	#[case] failure: McpFailure,
	#[case] wire: &str,
	#[case] code: &str,
) {
	assert_eq!(failure.wire(), wire);
	assert_eq!(failure.explain().code().as_str(), code);
}

#[rstest]
#[case(Admission::DirectionRequired, "external_agent_direction_required")]
#[case(Admission::ArgumentsInvalid, "external_agent_arguments_invalid")]
#[case(Admission::PromptRequired, "external_agent_prompt_required")]
#[case(Admission::MaterialKind, "external_agent_material_kind")]
#[case(Admission::MaterialLimits, "external_agent_material_limits")]
#[case(Admission::JobTooLarge, "external_agent_job_too_large")]
#[case(
	Admission::ContinuedMaterialChanged,
	"external_agent_continued_material_changed"
)]
#[case(Admission::RunnerUnavailable, "external_agent_runner_unavailable")]
fn a_delegation_refused_before_a_job_keeps_its_code(
	#[case] admission: Admission,
	#[case] code: &str,
) {
	assert_eq!(admission.explain().code().as_str(), code);
}

#[rstest]
#[case::cancelled(json!({"status":"cancelled"}), AgentStatus::Failed, "external_agent_cancelled")]
#[case::failed(json!({"status":"failed"}), AgentStatus::Failed, "external_agent_failed")]
#[case::material_changed(
	json!({"status":"failed", "cause": external_agent::MATERIAL_CHANGED}),
	AgentStatus::Rejected,
	"external_agent_material_changed"
)]
#[case::uncertain(json!({"status":"uncertain"}), AgentStatus::Uncertain, "external_agent_outcome_unknown")]
#[case::never_done(json!({"status":"something_new"}), AgentStatus::Uncertain, "external_agent_unknown_status")]
#[case::no_status(json!({}), AgentStatus::Uncertain, "external_agent_unknown_status")]
#[case::rate_limited_before_the_prompt(
	json!({"status":"rate_limited", "prompt_queued": false}),
	AgentStatus::Failed,
	"external_agent_rate_limited"
)]
#[case::rate_limited_after_the_prompt(
	json!({"status":"rate_limited"}),
	AgentStatus::Uncertain,
	"external_agent_rate_limited"
)]
#[case::no_api_key(
	json!({"status":"anthropic_api_key_required", "prompt_queued": false}),
	AgentStatus::Rejected,
	"external_agent_api_key_required"
)]
fn a_job_receipt_that_did_not_complete_says_how(
	#[case] receipt: Value,
	#[case] status: AgentStatus,
	#[case] code: &str,
) {
	let result = external_agent::result(receipt);

	assert_eq!(result.status(), status);
	assert_eq!(result.explanation().unwrap().code().as_str(), code);
}

#[rstest]
#[case("prepared")]
#[case("submitted")]
#[case("running")]
#[case("cancelling")]
#[case("completed")]
fn a_job_that_runs_or_completed_is_done(#[case] status: &str) {
	let receipt = json!({"status": status, "operation_id": "o"});

	assert_eq!(
		external_agent::result(receipt.clone()),
		AgentResult::Done { data: receipt }
	);
}

#[rstest]
#[case::denied(json!({"status":"blocked","approval_state":"denied"}), AgentStatus::Rejected, "outbound_denied")]
#[case::expired(json!({"status":"blocked","approval_state":"expired"}), AgentStatus::Rejected, "outbound_approval_expired")]
#[case::home_declined(
	json!({"status":"blocked","error":outbound::code::HOME_DECLINED}),
	AgentStatus::Rejected,
	"outbound_home_declined"
)]
#[case::refused(json!({"status":"blocked","error":"no"}), AgentStatus::Rejected, "outbound_refused")]
#[case::attempted(
	json!({"status":"blocked","approval_state":"revoked","effects_may_have_occurred":true}),
	AgentStatus::Uncertain,
	"outbound_approval_revoked"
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
