//! Why an operation was refused, for code and logs inside this Node.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// The internal reason carried by `Error::ForbiddenBecause`.
///
/// It never reaches the caller: a refusal with a reason and one without read the same over HTTP
/// and to a model (ADR 0120). A refusal whose reason is not known stays `Error::Forbidden`, so
/// there is no variant for an unspecified one.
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
}
