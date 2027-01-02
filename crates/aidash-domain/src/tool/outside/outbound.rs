//! Why an `outbound_get` did not end in a fetched response (#2199). The receipt is the projection
//! of the stored operation, which HTTP APIs read too, so it is classed here without adding to it.

use crate::agent_result::{AgentResult, Explain, Explanation, Quote, QuoteAuthor, SameCall};
use crate::{agent_code, statement};
use serde_json::Value;

/// The codes the operation's `error` holds.
pub mod code {
	pub const EFFECT_UNCERTAIN: &str = "OUTBOUND_EFFECT_UNCERTAIN";
	pub const RESPONSE_LIMIT: &str = "OUTBOUND_RESPONSE_LIMIT";
	pub const STOPPED: &str = "OUTBOUND_STOPPED";
	pub use crate::capabilities::operations::withdrawal::AUTHORITY_WITHDRAWN;
}

/// The key that says whether the fetch may have been made.
const EFFECTS_MAY_HAVE_OCCURRED: &str = "effects_may_have_occurred";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outbound {
	/// Refused before the fetch began.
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
		use SameCall::{MaySucceed, Unknown};
		let (code, message, same_call) = match self {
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
		Some("running" | "completed") => return AgentResult::Done { data: receipt },
		Some("blocked") => Outbound::Refused,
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
	if let Some(error) = error {
		let words = error
			.as_str()
			.map_or_else(|| error.to_string(), str::to_owned);
		explanation = explanation.quoting(Quote::new(QuoteAuthor::Records, words));
	}
	if outbound == Outbound::Unknown {
		explanation = explanation.quoting(Quote::new(QuoteAuthor::Records, receipt.to_string()));
	}
	match outbound {
		Outbound::Refused if !attempted => AgentResult::rejected(&explanation),
		// The response was read and discarded: known not to have succeeded.
		Outbound::ResponseLimit => AgentResult::failed(&explanation, true),
		Outbound::Refused
		| Outbound::EffectUnknown
		| Outbound::Stopped
		| Outbound::AuthorityWithdrawn
		| Outbound::Unknown => AgentResult::uncertain(&explanation),
	}
}
