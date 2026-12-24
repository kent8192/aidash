//! Why a delegation to an External Agent did not end in its answer (#2199).

use crate::agent_result::{
	AgentResult, Explain, Explanation, Quote, QuoteAuthor, SameCall, ToolName,
};
use crate::capabilities::operations::withdrawal::AUTHORITY_WITHDRAWN;
use crate::{agent_code, statement};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// A delegation refused before any job was accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Admission {
	DirectionRequired,
	ArgumentsInvalid,
	PromptRequired,
	MaterialKind,
	MaterialLimits,
	JobTooLarge,
	/// A material of the exchange being continued is no longer the one it sent.
	ContinuedMaterialChanged,
	RunnerUnavailable,
}

impl Explain for Admission {
	fn explain(&self) -> Explanation {
		let (code, message) = match self {
			Self::DirectionRequired => (
				agent_code!("external_agent_direction_required"),
				statement!(
					"External Agent delegation needs an explicit direction from the requester or an Agent Instruction for the selected harness. No job was started."
				),
			),
			Self::ArgumentsInvalid => (
				agent_code!("external_agent_arguments_invalid"),
				statement!("The delegation arguments could not be read. No job was started."),
			),
			Self::PromptRequired => (
				agent_code!("external_agent_prompt_required"),
				statement!("The delegation has no prompt. No job was started."),
			),
			Self::MaterialKind => (
				agent_code!("external_agent_material_kind"),
				statement!(
					"External Agent materials are of kind file or scratch. No job was started."
				),
			),
			Self::MaterialLimits => (
				agent_code!("external_agent_material_limits"),
				statement!(
					"The selected materials exceed the workspace limits or repeat a file. No job was started."
				),
			),
			Self::JobTooLarge => (
				agent_code!("external_agent_job_too_large"),
				statement!("The job exceeds the Runner's size limit. No job was started."),
			),
			Self::ContinuedMaterialChanged => (
				agent_code!("external_agent_continued_material_changed"),
				statement!(
					"A material of the continued exchange has changed since it was sent. No job was started."
				),
			),
			Self::RunnerUnavailable => (
				agent_code!("external_agent_runner_unavailable"),
				statement!("The Runner does not run External Agent jobs. No job was started."),
			),
		};
		Explanation::new(code, message, SameCall::FailsAgain)
	}
}

/// How a job that did not complete ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Job {
	Cancelled,
	Failed,
	/// The authority the job ran under was withdrawn before it finished.
	Withdrawn,
	/// A material changed while it was staged, so the job was not started.
	MaterialChanged,
	Uncertain,
	AuthenticationRequired,
	/// The sign-in the job waited for was completed; the job was not.
	SignedIn,
	SignedInAgain,
	SignInBusy,
	AllowanceExhausted,
	RateLimited,
	ApiKeyRejected,
	ApiKeyRequired,
	/// A status this Aidash does not know.
	Unknown,
}

impl Explain for Job {
	fn explain(&self) -> Explanation {
		use SameCall::{MaySucceed, Unknown};
		let (code, message, same_call) = match self {
			Self::Cancelled => (
				agent_code!("external_agent_cancelled"),
				statement!("The External Agent's turn was cancelled."),
				Unknown,
			),
			Self::Failed => (
				agent_code!("external_agent_failed"),
				statement!("The External Agent's job failed."),
				Unknown,
			),
			Self::Withdrawn => (
				agent_code!("external_agent_authority_withdrawn"),
				statement!(
					"The authority for the External Agent's job was withdrawn before it finished."
				),
				Unknown,
			),
			Self::MaterialChanged => (
				agent_code!("external_agent_material_changed"),
				statement!("A material changed while it was sent, so the job was not started."),
				MaySucceed,
			),
			Self::Uncertain => (
				agent_code!("external_agent_outcome_unknown"),
				statement!("Whether the External Agent's work took place is unknown."),
				Unknown,
			),
			Self::AuthenticationRequired => (
				agent_code!("external_agent_authentication_required"),
				statement!("The External Agent's account is not signed in."),
				MaySucceed,
			),
			Self::SignedIn => (
				agent_code!("external_agent_signed_in"),
				statement!(
					"The sign-in this job waited for is complete. The job itself did not complete."
				),
				MaySucceed,
			),
			Self::SignedInAgain => (
				agent_code!("external_agent_signed_in_again"),
				statement!("The account signed in again after this work started."),
				MaySucceed,
			),
			Self::SignInBusy => (
				agent_code!("external_agent_sign_in_busy"),
				statement!("Another task is already asking for this sign-in."),
				MaySucceed,
			),
			Self::AllowanceExhausted => (
				agent_code!("external_agent_allowance_exhausted"),
				statement!("The External Agent's account has no allowance left."),
				MaySucceed,
			),
			Self::RateLimited => (
				agent_code!("external_agent_rate_limited"),
				statement!("The External Agent's service limited the rate of requests."),
				MaySucceed,
			),
			Self::ApiKeyRejected => (
				agent_code!("external_agent_api_key_rejected"),
				statement!("The External Agent's service rejected the API key."),
				MaySucceed,
			),
			Self::ApiKeyRequired => (
				agent_code!("external_agent_api_key_required"),
				statement!(
					"The External Agent needs an active secret named 'anthropic_api_key' that permits api.anthropic.com, and none is in place. No job was started."
				),
				MaySucceed,
			),
			Self::Unknown => (
				agent_code!("external_agent_unknown_status"),
				statement!("The job's status is not one Aidash knows; its record is quoted here."),
				Unknown,
			),
		};
		Explanation::new(code, message, same_call)
	}
}

/// The fields of a job's receipt that are Aidash's record of it. A receipt's `message` is left
/// out: the statement says what it said.
const RECORD: [&str; 25] = [
	"status",
	"operation_id",
	"exchange_id",
	"previous_exchange_id",
	"delegation_id",
	"session",
	"stop_reason",
	"prompt_queued",
	"effects_may_have_occurred",
	"allowance_resets_at",
	"retry_after_secs",
	"artifacts",
	"artifacts_error",
	"findings",
	"findings_exchange_id",
	"harness",
	"response_truncated",
	"history_truncated",
	"termination_confirmed",
	"recovered_exchange_id",
	"retry_after_sign_in",
	"sign_in_completed",
	"sign_in_outcome",
	"allowance_resume_reason",
	"allowance_wait_ms",
];

const EFFECTS_MAY_HAVE_OCCURRED: &str = "effects_may_have_occurred";

/// A job receipt as the Agent reads it. A job that is running, or completed, is `done`; a
/// status Aidash does not know is never `done`.
pub fn result(receipt: Value) -> AgentResult {
	let status = receipt.get("status").and_then(Value::as_str);
	let queued = receipt.get("prompt_queued").and_then(Value::as_bool);
	let job = match status {
		Some("prepared" | "submitted" | "running" | "cancelling" | "completed") => {
			return AgentResult::Done { data: receipt };
		}
		// A withdrawal during a sign-in leaves the status the job already had.
		_ if receipt["error"] == AUTHORITY_WITHDRAWN => Job::Withdrawn,
		Some("withdrawn") => Job::Withdrawn,
		Some("cancelled") => Job::Cancelled,
		Some("failed") if receipt[CAUSE] == MATERIAL_CHANGED => Job::MaterialChanged,
		Some("failed") => Job::Failed,
		Some("uncertain") => Job::Uncertain,
		Some("authenticated") => Job::SignedIn,
		// A sign-in that ended without signing in writes the retry flag too, beside its own
		// `sign_in_completed`.
		Some("authentication_required")
			if receipt.get("retry_after_sign_in").is_some()
				&& receipt.get("sign_in_completed").is_none() =>
		{
			Job::SignedInAgain
		}
		Some("authentication_required") if receipt.get("sign_in_pending").is_some() => {
			Job::SignInBusy
		}
		Some("authentication_required") => Job::AuthenticationRequired,
		Some("allowance_exhausted") => Job::AllowanceExhausted,
		Some("rate_limited") => Job::RateLimited,
		Some("api_key_rejected" | "anthropic_api_key_rejected") => Job::ApiKeyRejected,
		Some("anthropic_api_key_required" | "api_key_required") => Job::ApiKeyRequired,
		Some(_) | None => Job::Unknown,
	};
	let error = quoted(job.explain(), &receipt);
	match job {
		Job::MaterialChanged => AgentResult::rejected(&error),
		Job::ApiKeyRequired if queued == Some(false) => AgentResult::rejected(&error),
		Job::Uncertain | Job::Unknown => AgentResult::uncertain(&error),
		Job::Withdrawn if receipt[EFFECTS_MAY_HAVE_OCCURRED] == false => {
			AgentResult::failed(&error, false)
		}
		Job::Withdrawn => AgentResult::uncertain(&error),
		Job::Cancelled | Job::Failed => AgentResult::failed(&error, queued != Some(false)),
		// A queued prompt may have had effects whatever stopped it.
		Job::AuthenticationRequired
		| Job::SignedIn
		| Job::SignedInAgain
		| Job::SignInBusy
		| Job::AllowanceExhausted
		| Job::RateLimited
		| Job::ApiKeyRejected
		| Job::ApiKeyRequired => {
			if queued == Some(false) {
				AgentResult::failed(&error, false)
			} else {
				AgentResult::uncertain(&error)
			}
		}
	}
}

/// The key of a job receipt that names why it failed, when Aidash knows.
pub const CAUSE: &str = "cause";
/// The [`CAUSE`] of a job whose material changed while it was staged.
pub const MATERIAL_CHANGED: &str = "material_changed";

/// The External Agent's words under its own name, and Aidash's record of the job under the
/// Node's: a result that is not `done` carries no data, so both travel as quotes.
fn quoted(mut explanation: Explanation, receipt: &Value) -> Explanation {
	if let Some(response) = receipt
		.get("response")
		.and_then(Value::as_str)
		.filter(|response| !response.is_empty())
		&& let Some(name) = ToolName::parse(crate::external_agent::TOOL)
	{
		explanation = explanation.quoting(Quote::new(QuoteAuthor::Tool { name }, response));
	}
	let record: Map<String, Value> = RECORD
		.iter()
		.filter_map(|field| {
			let value = receipt.get(*field).filter(|value| !value.is_null())?;
			Some(((*field).to_owned(), value.clone()))
		})
		.collect();
	explanation.quoting(Quote::new(
		QuoteAuthor::Node,
		Value::Object(record).to_string(),
	))
}
