//! Why an operation was refused: for code and logs, and for an Agent.

use crate::agent_result::{Explain, Explanation, SameCall};
use crate::{agent_code, statement};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// The internal reason carried by `Error::ForbiddenBecause`.
///
/// HTTP callers read plain `forbidden` (ADR 0120). An Agent reads why a resource it can see was
/// refused (ADR 0258); for one it cannot see, the words are those of a resource that does not
/// exist. Every refusal states a reason, so there is no variant for an unspecified one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ForbiddenReason {
	/// What the caller named is absent or hidden. An Agent reads it as "does not exist".
	NotVisible,
	/// It belongs to another Tenant, Workspace, Task or Run, or may not be used in this one. An
	/// Agent reads it as "does not exist".
	WrongScope,
	/// Only an Owner of the Tenant may do this (ADR 0285).
	OwnerOnly,
	/// Only an Owner or an Administrator of the Tenant may do this (ADR 0285).
	AdministratorOnly,
	/// Only the Task's Requester agrees to a change of its Goal (ADR 0283).
	RequesterOnly,
	/// Only the Task's Requester, or an Owner or Administrator of the Tenant, may answer this
	/// (ADR 0289).
	RequesterOrAdministratorOnly,
	/// The kind of actor or session may not do this.
	ActorNotAllowed,
	AccountSuspended,
	/// A membership, a consent or an execution generation moved on since admission.
	AuthorityChanged,
	/// A read this rests on is no longer permitted.
	ReadRecheckFailed,
	/// A binding, declaration, consent or membership the call needs is not there.
	NotGranted,
	/// The External Agent's login cannot be kept away from arbitrary commands here (ADR 0295 OA1/OA5).
	CredentialsNotIsolated,
	/// A Tenant administrator cannot waive a dependency policy rule marked mandatory by the Deployment.
	MandatoryRule,
}

/// What an Agent reads for a row that does not exist, and so for one that is hidden from it.
pub fn not_found() -> Explanation {
	Explanation::new(
		agent_code!("not_found"),
		statement!("What the call names was not found."),
		SameCall::FailsAgain,
	)
}

impl Explain for ForbiddenReason {
	fn explain(&self) -> Explanation {
		let (code, message, same_call) = match self {
			// The caller may not know that the resource exists.
			Self::NotVisible | Self::WrongScope => return not_found(),
			Self::OwnerOnly => (
				agent_code!("owner_only"),
				statement!("Only an Owner of this Tenant may do this."),
				SameCall::FailsAgain,
			),
			Self::AdministratorOnly => (
				agent_code!("administrator_only"),
				statement!("Only an Owner or Administrator of this Tenant may do this."),
				SameCall::FailsAgain,
			),
			Self::RequesterOnly => (
				agent_code!("requester_only"),
				statement!("Only the Requester of this Task may do this."),
				SameCall::FailsAgain,
			),
			Self::RequesterOrAdministratorOnly => (
				agent_code!("requester_or_administrator_only"),
				statement!(
					"Only the Requester of this Task, or an Owner or Administrator of this Tenant, may do this."
				),
				SameCall::FailsAgain,
			),
			Self::ActorNotAllowed => (
				agent_code!("actor_not_allowed"),
				statement!("This kind of actor or session may not make this call."),
				SameCall::FailsAgain,
			),
			Self::AccountSuspended => (
				agent_code!("account_suspended"),
				statement!("The account this Run acts for is suspended."),
				SameCall::FailsAgain,
			),
			Self::AuthorityChanged => (
				agent_code!("authority_changed"),
				statement!("The authority this call was admitted under has changed since then."),
				SameCall::MaySucceed,
			),
			Self::ReadRecheckFailed => (
				agent_code!("read_recheck_failed"),
				statement!("A permission to read that this call rests on no longer holds."),
				SameCall::Unknown,
			),
			Self::NotGranted => (
				agent_code!("not_granted"),
				statement!(
					"A binding, declaration, consent or membership that this call needs is not in place."
				),
				SameCall::Unknown,
			),
			Self::CredentialsNotIsolated => (
				agent_code!("credentials_not_isolated"),
				statement!(
					"This External Agent cannot run on a personal subscription here, because its login could not be kept away from commands. Use a Connection."
				),
				SameCall::FailsAgain,
			),
			Self::MandatoryRule => (
				agent_code!("mandatory_rule"),
				statement!(
					"A Tenant administrator cannot waive a dependency policy rule that the Deployment marks as mandatory."
				),
				SameCall::FailsAgain,
			),
		};
		Explanation::new(code, message, same_call)
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use rstest::rstest;

	#[rstest]
	#[case(ForbiddenReason::NotVisible)]
	#[case(ForbiddenReason::WrongScope)]
	fn a_hidden_resource_reads_like_one_that_does_not_exist(#[case] reason: ForbiddenReason) {
		assert_eq!(reason.explain(), not_found());
	}

	#[rstest]
	#[case(ForbiddenReason::OwnerOnly, "owner_only")]
	#[case(ForbiddenReason::AdministratorOnly, "administrator_only")]
	#[case(ForbiddenReason::RequesterOnly, "requester_only")]
	#[case(
		ForbiddenReason::RequesterOrAdministratorOnly,
		"requester_or_administrator_only"
	)]
	#[case(ForbiddenReason::ActorNotAllowed, "actor_not_allowed")]
	#[case(ForbiddenReason::AccountSuspended, "account_suspended")]
	#[case(ForbiddenReason::AuthorityChanged, "authority_changed")]
	#[case(ForbiddenReason::ReadRecheckFailed, "read_recheck_failed")]
	#[case(ForbiddenReason::NotGranted, "not_granted")]
	#[case(ForbiddenReason::CredentialsNotIsolated, "credentials_not_isolated")]
	#[case(ForbiddenReason::MandatoryRule, "mandatory_rule")]
	fn a_visible_resource_states_its_reason(#[case] reason: ForbiddenReason, #[case] code: &str) {
		let explanation = reason.explain();

		assert_eq!(explanation.code().as_str(), code);
		assert_ne!(explanation.message(), not_found().message());
		assert_eq!(
			explanation.same_call() == SameCall::MaySucceed,
			reason == ForbiddenReason::AuthorityChanged
		);
	}
}
