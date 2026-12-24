//! Why an operation was refused: for code and logs inside this Node, and for an Agent.

use crate::agent_result::{Explain, Explanation, SameCall};
use crate::{agent_code, statement};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// The internal reason carried by `Error::ForbiddenBecause`.
///
/// HTTP callers and other Nodes read plain `forbidden`, with or without a reason (ADR 0120). An
/// Agent reads why a resource it can see was refused (ADR 0258); for one it cannot see, the words
/// are those of a resource that does not exist. Every refusal states one, so there is no
/// variant for an unspecified reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ForbiddenReason {
	PolicyDenied,
	ReadRecheckFailed,
	CrossNodeGrantRevoked,
	CapabilityUnapproved,
	ThreadVisibilityDenied,
	DriveAccessDenied,
	AccountSuspended,
	HandoffProvenanceDenied,
	// A row the caller named is absent or hidden. An Agent reads it as "does not exist".
	NotVisible,
	// The Tenant, Node, Thread, owner or subject does not match. An Agent reads it as
	// "does not exist".
	WrongScope,
	// The kind of actor or session (Deployment Administrator, browser session, Subject) may
	// not do this.
	ActorNotAllowed,
	// An epoch, policy revision, grant or authorization basis moved on since admission.
	AuthorityChanged,
	// A remote Run used something that only a local one may.
	LocalRunOnly,
	// A binding, declaration or approval the call needs is not there.
	NotGranted,
	// The creator of a Subnode reads its Thread and never writes it.
	SubnodeThreadReadOnly,
	// The Conductor was to lead a Thread that is not a Conducted Thread.
	ThreadNotConducted,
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
			Self::NotVisible | Self::WrongScope | Self::ThreadVisibilityDenied => {
				return not_found();
			}
			Self::PolicyDenied => (
				agent_code!("policy_denied"),
				statement!("This Node's policy does not permit this call."),
				SameCall::FailsAgain,
			),
			Self::ReadRecheckFailed => (
				agent_code!("read_recheck_failed"),
				statement!("A permission to read that this call rests on no longer holds."),
				SameCall::Unknown,
			),
			Self::CrossNodeGrantRevoked => (
				agent_code!("cross_node_grant_revoked"),
				statement!("The grant this call needs on another Node has been revoked."),
				SameCall::FailsAgain,
			),
			Self::CapabilityUnapproved => (
				agent_code!("capability_unapproved"),
				statement!("Catalog Approval does not cover a capability this call needs."),
				SameCall::FailsAgain,
			),
			// The same words for a missing file and a forbidden one, so neither is disclosed.
			Self::DriveAccessDenied => (
				agent_code!("drive_access_refused"),
				statement!(
					"This Node refused this Drive call. Drive tools read only paths that a Drive \
					 Read Grant of this Agent covers, on the Run's own Node."
				),
				SameCall::FailsAgain,
			),
			Self::AccountSuspended => (
				agent_code!("account_suspended"),
				statement!("The account this Run acts for is suspended."),
				SameCall::FailsAgain,
			),
			Self::HandoffProvenanceDenied => (
				agent_code!("handoff_provenance_denied"),
				statement!("The source of this handoff could not be confirmed."),
				SameCall::Unknown,
			),
			Self::ActorNotAllowed => (
				agent_code!("actor_not_allowed"),
				statement!("This kind of actor or session may not make this call."),
				SameCall::FailsAgain,
			),
			Self::AuthorityChanged => (
				agent_code!("authority_changed"),
				statement!("The authority this call was admitted under has changed since then."),
				SameCall::MaySucceed,
			),
			Self::LocalRunOnly => (
				agent_code!("local_run_only"),
				statement!(
					"Only a local Run may make this call, and this Run executes for another Node."
				),
				SameCall::FailsAgain,
			),
			Self::SubnodeThreadReadOnly => (
				agent_code!("subnode_thread_read_only"),
				statement!(
					"A Subnode's Thread is read-only to the Agent that created the Subnode: it can be read, not written."
				),
				SameCall::FailsAgain,
			),
			Self::ThreadNotConducted => (
				agent_code!("thread_not_conducted"),
				statement!(
					"The Conductor leads only a Conducted Thread, and this Thread is not one."
				),
				SameCall::FailsAgain,
			),
			Self::NotGranted => (
				agent_code!("not_granted"),
				statement!(
					"A binding, declaration or approval that this call needs is not in place."
				),
				SameCall::Unknown,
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
	#[case(ForbiddenReason::ThreadVisibilityDenied)]
	fn a_hidden_resource_reads_like_one_that_does_not_exist(#[case] reason: ForbiddenReason) {
		assert_eq!(reason.explain(), not_found());
	}

	#[rstest]
	#[case(ForbiddenReason::PolicyDenied, "policy_denied")]
	#[case(ForbiddenReason::ReadRecheckFailed, "read_recheck_failed")]
	#[case(ForbiddenReason::CrossNodeGrantRevoked, "cross_node_grant_revoked")]
	#[case(ForbiddenReason::CapabilityUnapproved, "capability_unapproved")]
	#[case(ForbiddenReason::DriveAccessDenied, "drive_access_refused")]
	#[case(ForbiddenReason::AccountSuspended, "account_suspended")]
	#[case(ForbiddenReason::HandoffProvenanceDenied, "handoff_provenance_denied")]
	#[case(ForbiddenReason::ActorNotAllowed, "actor_not_allowed")]
	#[case(ForbiddenReason::AuthorityChanged, "authority_changed")]
	#[case(ForbiddenReason::LocalRunOnly, "local_run_only")]
	#[case(ForbiddenReason::NotGranted, "not_granted")]
	#[case(ForbiddenReason::SubnodeThreadReadOnly, "subnode_thread_read_only")]
	#[case(ForbiddenReason::ThreadNotConducted, "thread_not_conducted")]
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
