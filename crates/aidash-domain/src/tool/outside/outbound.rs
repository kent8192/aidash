//! Why an `outbound_get` did not end in a fetched response (#2199). The receipt is the
//! approval record's projection, which HTTP APIs read too, so it is classed here without
//! adding to it.

use crate::agent_result::{AgentResult, Explain, Explanation, Quote, QuoteAuthor, SameCall};
use crate::{agent_code, statement};
use serde_json::Value;

/// The codes an outbound record's `error` holds.
pub mod code {
	pub const HOME_DECLINED: &str = "OUTBOUND_HOME_DECLINED";
	pub const HOME_EXPIRED: &str = "OUTBOUND_HOME_EXPIRED";
	pub const EFFECT_UNCERTAIN: &str = "OUTBOUND_EFFECT_UNCERTAIN";
	pub const RESPONSE_LIMIT: &str = "OUTBOUND_RESPONSE_LIMIT";
	pub const STOPPED: &str = "OUTBOUND_STOPPED";
	pub use crate::capabilities::operations::withdrawal::AUTHORITY_WITHDRAWN;
}

/// The key of the record that says whether the fetch may have been made.
const EFFECTS_MAY_HAVE_OCCURRED: &str = "effects_may_have_occurred";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outbound {
	Denied,
	ApprovalExpired,
	ApprovalRevoked,
	Blocked,
	HomeDeclined,
	HomeExpired,
	/// Refused before an approval record was made.
	Refused,
	EffectUnknown,
	ResponseLimit,
	Stopped,
	AuthorityWithdrawn,
	/// A state or code this Aidash does not know.
	Unknown,
}

impl Explain for Outbound {
	fn explain(&self) -> Explanation {
		use SameCall::{FailsAgain, MaySucceed, Unknown};
		let (code, message, same_call) = match self {
			Self::Denied => (
				agent_code!("outbound_denied"),
				statement!("The approval for this outbound read was denied. Nothing was fetched."),
				FailsAgain,
			),
			Self::ApprovalExpired => (
				agent_code!("outbound_approval_expired"),
				statement!("The approval for this outbound read expired. Nothing was fetched."),
				Unknown,
			),
			Self::ApprovalRevoked => (
				agent_code!("outbound_approval_revoked"),
				statement!("The approval for this outbound read was revoked. Nothing was fetched."),
				Unknown,
			),
			Self::Blocked => (
				agent_code!("outbound_blocked"),
				statement!("This outbound read was blocked and nothing was fetched."),
				Unknown,
			),
			Self::HomeDeclined => (
				agent_code!("outbound_home_declined"),
				statement!("The Home's person declined this outbound read. Nothing was fetched."),
				FailsAgain,
			),
			Self::HomeExpired => (
				agent_code!("outbound_home_expired"),
				statement!(
					"The Home's person did not answer this outbound read in time. Nothing was fetched."
				),
				Unknown,
			),
			Self::Refused => (
				agent_code!("outbound_refused"),
				statement!("This outbound read was refused; the reason is quoted here."),
				Unknown,
			),
			Self::EffectUnknown => (
				agent_code!("outbound_effect_unknown"),
				statement!("Whether the fetch happened is unknown."),
				Unknown,
			),
			Self::ResponseLimit => (
				agent_code!("outbound_response_limit"),
				statement!("The response was larger than the limit, so it was not kept."),
				Unknown,
			),
			Self::Stopped => (
				agent_code!("outbound_stopped"),
				statement!("The fetch stopped before it finished."),
				MaySucceed,
			),
			Self::AuthorityWithdrawn => (
				agent_code!("outbound_authority_withdrawn"),
				statement!("The authority for the fetch was withdrawn before it finished."),
				Unknown,
			),
			Self::Unknown => (
				agent_code!("outbound_outcome_unknown"),
				statement!(
					"The outcome of this outbound read is unknown; its record is quoted here."
				),
				Unknown,
			),
		};
		Explanation::new(code, message, same_call)
	}
}

/// An `outbound_get` receipt as the Agent reads it.
pub fn result(receipt: Value) -> AgentResult {
	if let Some(refused) = super::super::ReceiptRefusal::result(&receipt) {
		return refused;
	}
	let error = receipt.get("error").filter(|error| !error.is_null());
	let recorded = error.and_then(|error| {
		error
			.as_str()
			.or_else(|| error.get("code").and_then(Value::as_str))
	});
	let attempted = receipt.get(EFFECTS_MAY_HAVE_OCCURRED) == Some(&Value::Bool(true));
	let outbound = match receipt.get("status").and_then(Value::as_str) {
		Some("approval_required" | "running" | "completed") => {
			return AgentResult::Done { data: receipt };
		}
		Some("blocked") => match (
			recorded,
			receipt.get("approval_state").and_then(Value::as_str),
		) {
			(Some(code::HOME_DECLINED), _) => Outbound::HomeDeclined,
			(Some(code::HOME_EXPIRED), _) => Outbound::HomeExpired,
			(_, Some("denied")) => Outbound::Denied,
			(_, Some("expired")) => Outbound::ApprovalExpired,
			(_, Some("revoked")) => Outbound::ApprovalRevoked,
			(_, Some("blocked")) => Outbound::Blocked,
			(_, None) => Outbound::Refused,
			(_, Some(_)) => Outbound::Unknown,
		},
		Some("uncertain") => match recorded {
			Some(code::EFFECT_UNCERTAIN) => Outbound::EffectUnknown,
			Some(code::RESPONSE_LIMIT) => Outbound::ResponseLimit,
			Some(code::STOPPED) => Outbound::Stopped,
			Some(code::AUTHORITY_WITHDRAWN) => Outbound::AuthorityWithdrawn,
			Some(_) | None => Outbound::Unknown,
		},
		Some(_) | None => Outbound::Unknown,
	};
	let mut explanation = outbound.explain();
	// The record's own words, which name the approval rule or the refusal it was given.
	if let Some(error) = error {
		let words = error
			.as_str()
			.map_or_else(|| error.to_string(), str::to_owned);
		explanation = explanation.quoting(Quote::new(QuoteAuthor::Node, words));
	}
	if outbound == Outbound::Unknown {
		explanation = explanation.quoting(Quote::new(QuoteAuthor::Node, receipt.to_string()));
	}
	match outbound {
		Outbound::Denied
		| Outbound::ApprovalExpired
		| Outbound::ApprovalRevoked
		| Outbound::Blocked
		| Outbound::HomeDeclined
		| Outbound::HomeExpired
		| Outbound::Refused => {
			if attempted {
				AgentResult::uncertain(&explanation)
			} else {
				AgentResult::rejected(&explanation)
			}
		}
		// The response was read and discarded: known not to have succeeded.
		Outbound::ResponseLimit => AgentResult::failed(&explanation, true),
		Outbound::EffectUnknown
		| Outbound::Stopped
		| Outbound::AuthorityWithdrawn
		| Outbound::Unknown => AgentResult::uncertain(&explanation),
	}
}
