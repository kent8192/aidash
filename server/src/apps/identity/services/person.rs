//! Who may exercise a person-only control (ADR 0193).
use crate::authorization::access::Access;
use crate::{Error, Result};
use reinhardt::core::exception::Error as FrameworkError;
use reinhardt::db::orm::Model;

use crate::apps::identity::models::AuthorizationCredential;

/// Whether a person made the request. A Run acts with a child credential issued
/// under a parent (ADR 0063), so a request carrying one is an Agent's, never a
/// person's.
pub(crate) async fn is_person(access: &mut Access) -> Result<bool> {
	let credential = AuthorizationCredential::objects()
		.filter(AuthorizationCredential::field_id().eq(access.identity.credential_id))
		.all_with_executor(&mut **access.tx)
		.await
		.map_err(FrameworkError::from)?
		.pop()
		.ok_or(Error::Unauthorized)?;
	Ok(credential.parent_id.is_none())
}

/// Refuse an Agent's request: person-only values are a person's to set.
pub(crate) async fn require_person(access: &mut Access) -> Result<()> {
	if is_person(access).await? {
		Ok(())
	} else {
		Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::ActorNotAllowed,
		))
	}
}
