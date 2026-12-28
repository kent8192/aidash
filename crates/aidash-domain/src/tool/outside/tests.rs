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
