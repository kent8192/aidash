use super::external_agent::{self, Admission, Job};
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
	"The approval for the MCP server's sampling request expired."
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
#[case(
	Admission::DirectionRequired,
	"external_agent_direction_required",
	"External Agent delegation needs an explicit direction from the requester or an Agent Instruction for the selected harness. No job was started."
)]
#[case(
	Admission::ArgumentsInvalid,
	"external_agent_arguments_invalid",
	"The delegation arguments could not be read. No job was started."
)]
#[case(
	Admission::PromptRequired,
	"external_agent_prompt_required",
	"The delegation has no prompt. No job was started."
)]
#[case(
	Admission::MaterialKind,
	"external_agent_material_kind",
	"External Agent materials are of kind file or scratch. No job was started."
)]
#[case(
	Admission::MaterialLimits,
	"external_agent_material_limits",
	"The selected materials exceed the workspace limits or repeat a file. No job was started."
)]
#[case(
	Admission::JobTooLarge,
	"external_agent_job_too_large",
	"The job exceeds the Runner's size limit. No job was started."
)]
#[case(
	Admission::ContinuedMaterialChanged,
	"external_agent_continued_material_changed",
	"A material of the continued exchange has changed since it was sent. No job was started."
)]
#[case(
	Admission::RunnerUnavailable,
	"external_agent_runner_unavailable",
	"The Runner does not run External Agent jobs. No job was started."
)]
fn a_delegation_refused_before_a_job_keeps_its_code_and_text(
	#[case] value: Admission,
	#[case] code: &str,
	#[case] message: &str,
) {
	let explanation = value.explain();
	assert_eq!(explanation.code().as_str(), code);
	assert_eq!(explanation.message().as_str(), message);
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
#[case::signed_in_before_the_prompt(
	json!({"status":"authenticated", "prompt_queued": false, "sign_in_completed": true}),
	AgentStatus::Failed,
	"external_agent_signed_in"
)]
#[case::signed_in_after_the_prompt(
	json!({"status":"authenticated", "prompt_queued": true, "sign_in_completed": true}),
	AgentStatus::Uncertain,
	"external_agent_signed_in"
)]
#[case::sign_in_not_completed(
	json!({
		"status":"authentication_required", "prompt_queued": false,
		"sign_in_completed": false, "retry_after_sign_in": false
	}),
	AgentStatus::Failed,
	"external_agent_authentication_required"
)]
#[case::another_job_signed_in(
	json!({"status":"authentication_required", "prompt_queued": false, "retry_after_sign_in": true}),
	AgentStatus::Failed,
	"external_agent_signed_in_again"
)]
#[case::withdrawn_before_it_ran(
	json!({"status":"withdrawn", "error":"AUTHORITY_WITHDRAWN", "effects_may_have_occurred": false}),
	AgentStatus::Failed,
	"external_agent_authority_withdrawn"
)]
#[case::withdrawn_while_it_ran(
	json!({"status":"withdrawn", "error":"AUTHORITY_WITHDRAWN", "effects_may_have_occurred": true}),
	AgentStatus::Uncertain,
	"external_agent_authority_withdrawn"
)]
#[case::withdrawn_during_a_sign_in(
	json!({"status":"authentication_required", "error":"AUTHORITY_WITHDRAWN"}),
	AgentStatus::Uncertain,
	"external_agent_authority_withdrawn"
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

#[rstest]
#[case(
	Job::Cancelled,
	"external_agent_cancelled",
	"The External Agent's turn was cancelled."
)]
#[case(
	Job::Failed,
	"external_agent_failed",
	"The External Agent's job failed."
)]
#[case(
	Job::Withdrawn,
	"external_agent_authority_withdrawn",
	"The authority for the External Agent's job was withdrawn before it finished."
)]
#[case(
	Job::MaterialChanged,
	"external_agent_material_changed",
	"A material changed while it was sent, so the job was not started."
)]
#[case(
	Job::Uncertain,
	"external_agent_outcome_unknown",
	"Whether the External Agent's work took place is unknown."
)]
#[case(
	Job::AuthenticationRequired,
	"external_agent_authentication_required",
	"The External Agent's account is not signed in."
)]
#[case(
	Job::SignedIn,
	"external_agent_signed_in",
	"The sign-in this job waited for is complete. The job itself did not complete."
)]
#[case(
	Job::SignedInAgain,
	"external_agent_signed_in_again",
	"The account signed in again after this work started."
)]
#[case(
	Job::SignInBusy,
	"external_agent_sign_in_busy",
	"Another task is already asking for this sign-in."
)]
#[case(
	Job::AllowanceExhausted,
	"external_agent_allowance_exhausted",
	"The External Agent's account has no allowance left."
)]
#[case(
	Job::RateLimited,
	"external_agent_rate_limited",
	"The External Agent's service limited the rate of requests."
)]
#[case(
	Job::ApiKeyRejected,
	"external_agent_api_key_rejected",
	"The External Agent's service rejected the API key."
)]
#[case(
	Job::ApiKeyRequired,
	"external_agent_api_key_required",
	"The External Agent needs an active secret named 'anthropic_api_key' that permits api.anthropic.com, and none is in place. No job was started."
)]
#[case(
	Job::Unknown,
	"external_agent_unknown_status",
	"The job's status is not one Aidash knows; its record is quoted here."
)]
fn an_unfinished_job_keeps_its_code_and_text(
	#[case] value: Job,
	#[case] code: &str,
	#[case] message: &str,
) {
	let explanation = value.explain();
	assert_eq!(explanation.code().as_str(), code);
	assert_eq!(explanation.message().as_str(), message);
}

#[rstest]
#[case(
	Outbound::Denied,
	"outbound_denied",
	"The approval for this outbound read was denied. Nothing was fetched."
)]
#[case(
	Outbound::ApprovalExpired,
	"outbound_approval_expired",
	"The approval for this outbound read expired. Nothing was fetched."
)]
#[case(
	Outbound::ApprovalRevoked,
	"outbound_approval_revoked",
	"The approval for this outbound read was revoked. Nothing was fetched."
)]
#[case(
	Outbound::Blocked,
	"outbound_blocked",
	"This outbound read was blocked and nothing was fetched."
)]
#[case(
	Outbound::HomeDeclined,
	"outbound_home_declined",
	"The Home's person declined this outbound read. Nothing was fetched."
)]
#[case(
	Outbound::HomeExpired,
	"outbound_home_expired",
	"The Home's person did not answer this outbound read in time. Nothing was fetched."
)]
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

/// The Agent reads why a waiting job was resumed although the result carries no data.
#[test]
fn an_unfinished_job_keeps_what_aidash_recorded_about_it() {
	let receipt = json!({
		"status": "allowance_exhausted",
		"allowance_resume_reason": "reported_reset",
		"allowance_wait_ms": 10
	});

	let result = external_agent::result(receipt.clone());

	let quotes = result.explanation().unwrap().quotes();
	assert_eq!(quotes.len(), 1);
	assert_eq!(
		serde_json::from_str::<Value>(quotes[0].text()).unwrap(),
		receipt
	);
}
