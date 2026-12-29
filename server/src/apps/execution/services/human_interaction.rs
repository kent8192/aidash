//! Request replay, Home journal approval expiration and answer validation without I/O.
use crate::apps::execution::serializers::human_requests::HumanRequest;
use crate::{Error, Result, domain::Run};
use aidash_domain::human_requests::HumanRequestState;
use chrono::{DateTime, Duration, Utc};
use serde_json::Value;

pub(crate) fn validate_request(kind: &str, prompt: &str, run: uuid::Uuid) -> Result<()> {
	if !matches!(
		kind,
		"QUESTION"
			| "APPROVAL_REQUIRED"
			| "CONFIRMATION"
			| "INFORMATION_REQUEST"
			| "MCP_ELICITATION"
			| "MCP_CONNECTION"
			| "BROWSER_HANDOVER"
			| "EXTERNAL_AGENT_SIGN_IN"
	) {
		return Err(Error::Invalid("unknown human request kind".into()));
	}
	validate_prompt(prompt)?;
	if kind == aidash_domain::browser::HANDOVER_REQUEST_KIND {
		// A prompt names its own Run only, so no Agent can point a screen at another.
		if handover_screen(prompt)?.run_id != run.to_string() {
			return Err(Error::Invalid(
				"BROWSER_HANDOVER prompt names another Run".into(),
			));
		}
	}
	if kind == aidash_domain::external_agent::SIGN_IN_REQUEST_KIND
		&& external_agent_sign_in(prompt)?.run_id != run.to_string()
	{
		return Err(Error::Invalid(
			"EXTERNAL_AGENT_SIGN_IN prompt names another Run".into(),
		));
	}
	Ok(())
}

pub(crate) fn validate_prompt(prompt: &str) -> Result<()> {
	if prompt.trim().is_empty() {
		return Err(Error::Invalid(
			"human request prompt must not be blank".into(),
		));
	}
	Ok(())
}

/// What the Browser Handover screen needs from a `BROWSER_HANDOVER` prompt
/// (ADR 0163). The Pod's address is not in it: the server resolves it from
/// the Runner whenever it is needed, because Pod addresses change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HandoverScreen {
	pub run_id: String,
	pub scratch_space_id: uuid::Uuid,
	pub screen_token: String,
}

#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct HandoverFacts {
	pub reason: String,
	pub run_id: String,
	pub scratch_space_id: uuid::Uuid,
	pub screen_token: String,
}

/// Non-secret routing metadata carried in an `EXTERNAL_AGENT_SIGN_IN` prompt
/// (ADR 0187). The live OAuth authorization URL is never stored in the prompt;
/// only the Run's requester may fetch it from the server.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ExternalAgentSignInFacts {
	pub reason: String,
	pub run_id: String,
	pub harness: aidash_domain::external_agent::Harness,
	pub external_agent_operation: uuid::Uuid,
	pub external_agent_job: uuid::Uuid,
}

/// Parse a `BROWSER_HANDOVER` prompt for an Agent Browser screen.
pub(crate) fn handover_screen(prompt: &str) -> Result<HandoverScreen> {
	let invalid = || Error::Invalid("BROWSER_HANDOVER prompt is invalid".into());
	let facts: HandoverFacts = serde_json::from_str(prompt).map_err(|_| invalid())?;
	aidash_domain::browser::validate_reason(&facts.reason)?;
	if !(16..=128).contains(&facts.screen_token.len())
		|| !facts
			.screen_token
			.bytes()
			.all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
	{
		return Err(invalid());
	}
	Ok(HandoverScreen {
		run_id: facts.run_id,
		scratch_space_id: facts.scratch_space_id,
		screen_token: facts.screen_token,
	})
}

/// Parse an `EXTERNAL_AGENT_SIGN_IN` prompt.
pub(crate) fn external_agent_sign_in(prompt: &str) -> Result<ExternalAgentSignInFacts> {
	let invalid = || Error::Invalid("EXTERNAL_AGENT_SIGN_IN prompt is invalid".into());
	let facts: ExternalAgentSignInFacts = serde_json::from_str(prompt).map_err(|_| invalid())?;
	aidash_domain::browser::validate_reason(&facts.reason)?;
	Ok(facts)
}

/// Whether an External Agent sign-in wait is still open.
pub(crate) fn external_agent_sign_in_open(request: &HumanRequest, now: DateTime<Utc>) -> bool {
	request.kind == aidash_domain::external_agent::SIGN_IN_REQUEST_KIND
		&& request.response.is_none()
		&& now
			< request.created_at + Duration::seconds(aidash_domain::external_agent::SIGN_IN_SECONDS)
}

/// Whether a Browser Handover's wait is over without an answer: it lasts
/// `HANDOVER_SECONDS` from the request, whatever the person's Answer Deadline.
pub(crate) fn handover_open(request: &HumanRequest, now: DateTime<Utc>) -> bool {
	request.kind == aidash_domain::browser::HANDOVER_REQUEST_KIND
		&& request.response.is_none()
		&& now < request.created_at + Duration::seconds(aidash_domain::browser::HANDOVER_SECONDS)
}

pub(crate) fn validate_replay(
	request: &HumanRequest,
	run: &Run,
	kind: &str,
	prompt: &str,
) -> Result<()> {
	if request.run_id != run.id || request.kind != kind || request.prompt != prompt {
		return Err(Error::Conflict(
			"human request key reused with different input".into(),
		));
	}
	Ok(())
}

/// Whether the human request a Run executing for another Node sent to that
/// Node asking for a Tool call approval has lapsed. Tool call approvals of a
/// Run on this Node are capability approvals and follow `approval_seconds`
/// (ADR 0075).
pub(crate) fn approval_expired(request: &HumanRequest, now: DateTime<Utc>) -> bool {
	request.kind == "APPROVAL_REQUIRED" && request.created_at + Duration::minutes(15) <= now
}

pub(crate) enum Answer {
	Replay,
	Write { response: Value, actor: String },
}

pub(crate) fn validate_response(response: &Value) -> Result<()> {
	if response.is_null() {
		return Err(Error::Invalid("a human response cannot be null".into()));
	}
	Ok(())
}

/// A person says what became of one tool call in the format its question names,
/// so that no text has to be read for it (ADR 0213).
pub(crate) fn validate_lost_call_answer(response: &Value) -> Result<()> {
	use aidash_domain::lost_call::{ANSWER_FORMAT, LostCallAnswer};
	if LostCallAnswer::read(response).is_none() {
		return Err(Error::Invalid(ANSWER_FORMAT.into()));
	}
	Ok(())
}

/// The only answer a person gives a Browser Handover: `{"done": bool}`.
pub(crate) fn valid_handover_answer(response: &Value) -> bool {
	response.as_object().is_some_and(|object| {
		object.len() == 1
			&& object.get("done").is_some_and(Value::is_boolean)
			&& serde_json::from_value::<aidash_domain::browser::HandoverAnswer>(response.clone())
				.is_ok()
	})
}

pub(crate) fn answer(
	request: &HumanRequest,
	run: &Run,
	response: Value,
	actor: &str,
) -> Result<Answer> {
	validate_response(&response)?;
	if let Some(existing) = &request.response {
		if HumanRequestState::read(Some(existing), request.answered_by.as_deref())
			== HumanRequestState::Closed
		{
			return Err(Error::Conflict(
				"human request closed because the run ended".into(),
			));
		}
		if existing == &response {
			return Ok(Answer::Replay);
		}
		return Err(Error::Conflict("human request already answered".into()));
	}
	if aidash_domain::external_agent::asks_reconciliation(&request.prompt) {
		aidash_domain::external_agent::ReconciliationChoice::from_response(&response)?;
	} else if aidash_domain::external_agent::HoldPrompt::parse(&request.prompt).is_some() {
		if actor != "system" {
			aidash_domain::external_agent::HoldChoice::from_response(&response)?;
		}
	} else if matches!(&run.state, crate::domain::RunState::Waiting(s) if matches!(s.as_ref(), crate::domain::WaitingState::Reconciliation { .. }))
		&& response.get("result").is_none()
	{
		return Err(Error::Invalid(
			"tool reconciliation requires a JSON object containing result".into(),
		));
	}
	// Only a completed OAuth authorization connects. Anyone who may answer can
	// decline, which resolves the waiting call as the deadline would (#1417).
	if request.kind == aidash_domain::oauth_connections::CONNECTION_REQUEST_KIND
		&& response != serde_json::json!({"connected":false})
	{
		return Err(Error::Invalid(
			"connect through the OAuth authorization flow".into(),
		));
	}
	if request.kind == aidash_domain::browser::HANDOVER_REQUEST_KIND && actor != "system" {
		if !valid_handover_answer(&response) {
			return Err(Error::Invalid(
				"a Browser Handover is answered with {\"done\": true or false} only".into(),
			));
		}
		if !handover_open(request, Utc::now()) {
			return Err(Error::Conflict("BROWSER_HANDOVER_EXPIRED".into()));
		}
	}
	if request.kind == aidash_domain::external_agent::SIGN_IN_REQUEST_KIND && actor != "system" {
		if response != serde_json::json!({"done": false}) {
			return Err(Error::Invalid(
				"complete External Agent sign-in through the OAuth callback flow or decline with {\"done\": false}"
					.into(),
			));
		}
		if !external_agent_sign_in_open(request, Utc::now()) {
			return Err(Error::Conflict("EXTERNAL_AGENT_SIGN_IN_EXPIRED".into()));
		}
	}
	if request.kind == "MCP_ELICITATION" {
		let prompt: Value = serde_json::from_str(&request.prompt)?;
		let deadline: DateTime<Utc> = serde_json::from_value(prompt["answer_by"].clone())?;
		if actor != "system" && deadline <= Utc::now() {
			return Err(Error::Conflict("MCP_INPUT_STALE_OR_EXPIRED".into()));
		}
		let form: aidash_domain::agent_plugin::interaction::ElicitationRequest =
			serde_json::from_str(&request.prompt)?;
		// Only the system's deadline closure may use the generic unanswered marker.
		if actor != "system" || response.get("answered").is_none() {
			if !matches!(
				response["action"].as_str(),
				Some("accept" | "decline" | "cancel")
			) {
				return Err(Error::Invalid("MCP_ELICITATION_ANSWER_INVALID".into()));
			}
			let value = form.response(&response)?;
			if value["action"] == "accept" {
				aidash_application::tools::validate_form_answer(&form.schema, &value["content"])?;
			}
		}
	}

	Ok(Answer::Write {
		response,
		actor: actor.into(),
	})
}

#[cfg(test)]
mod tests {
	use super::*;
	use serde_json::json;
	use uuid::Uuid;

	fn prompt(run: Uuid) -> String {
		json!({
			"reason": "X にログインしてください",
			"run_id": run.to_string(),
			"scratch_space_id": Uuid::new_v4().to_string(),
			"screen_token": "0123456789abcdefghij-_ABCDEF",
		})
		.to_string()
	}

	fn request(created_at: DateTime<Utc>, response: Option<Value>) -> HumanRequest {
		HumanRequest {
			answered_by: None,
			id: Uuid::new_v4(),
			thread_id: Uuid::new_v4(),
			run_id: Uuid::new_v4(),
			kind: aidash_domain::browser::HANDOVER_REQUEST_KIND.into(),
			prompt: prompt(Uuid::new_v4()),
			response,
			created_at,
			answer_by: None,
		}
	}

	#[test]
	fn a_handover_prompt_names_its_own_run_and_no_pod_address() {
		let run = Uuid::new_v4();
		let screen = handover_screen(&prompt(run)).unwrap();
		assert_eq!(screen.run_id, run.to_string());
		assert!(validate_request("BROWSER_HANDOVER", &prompt(run), run).is_ok());
		assert!(validate_request("BROWSER_HANDOVER", &prompt(run), Uuid::new_v4()).is_err());
		assert!(validate_request("BROWSER_HANDOVER", "{}", run).is_err());
		assert!(handover_screen("not json").is_err());
	}

	#[test]
	fn an_external_agent_sign_in_prompt_carries_only_routing_metadata() {
		let run = Uuid::new_v4();
		let facts = ExternalAgentSignInFacts {
			reason: "Sign in to Antigravity using the account you want this Task to use.".into(),
			run_id: run.to_string(),
			harness: aidash_domain::external_agent::Harness::Antigravity,
			external_agent_operation: Uuid::new_v4(),
			external_agent_job: Uuid::new_v4(),
		};
		let prompt = serde_json::to_string(&facts).unwrap();
		assert_eq!(external_agent_sign_in(&prompt).unwrap(), facts);
		assert!(validate_request("EXTERNAL_AGENT_SIGN_IN", &prompt, run).is_ok());
		assert!(validate_request("EXTERNAL_AGENT_SIGN_IN", &prompt, Uuid::new_v4()).is_err());
	}

	#[test]
	fn a_handover_is_answered_with_done_only() {
		assert!(valid_handover_answer(&json!({"done": true})));
		assert!(valid_handover_answer(&json!({"done": false})));
		for bad in [
			json!({}),
			json!({"done": "yes"}),
			json!({"done": true, "x": 1}),
			json!(true),
		] {
			assert!(!valid_handover_answer(&bad), "{bad}");
		}
	}

	#[test]
	fn a_handover_is_open_for_thirty_minutes_until_answered() {
		let now = Utc::now();
		assert!(handover_open(
			&request(now - Duration::minutes(29), None),
			now
		));
		assert!(!handover_open(
			&request(now - Duration::minutes(31), None),
			now
		));
		assert!(!handover_open(
			&request(now - Duration::minutes(1), Some(json!({"done": true}))),
			now
		));
	}
}
