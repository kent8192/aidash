//! Who may exercise a person-only control (ADR 0193).
use crate::authorization::access::Access;
use crate::{Error, Result};
use reinhardt::core::exception::Error as FrameworkError;
use reinhardt::db::orm::Model;

use crate::apps::identity::models::AuthorizationCredential;
use crate::apps::identity::repositories::approval_preferences;

/// The person behind a request. A Run acts with a child credential issued
/// under a parent (ADR 0063), so a request carrying one is an Agent's, never a
/// person's: person-only values refuse it.
pub(crate) async fn require_person(access: &mut Access) -> Result<()> {
	let credential = AuthorizationCredential::objects()
		.filter(AuthorizationCredential::field_id().eq(access.identity.credential_id))
		.all_with_executor(&mut **access.tx)
		.await
		.map_err(FrameworkError::from)?
		.pop()
		.ok_or(Error::Unauthorized)?;
	if credential.parent_id.is_some() {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::ActorNotAllowed,
		));
	}
	Ok(())
}

/// Whether the request's words are shown to be a person's own: a user subject's
/// credential, not a Run's child credential (ADR 0063) or delegated read. It
/// labels words, so whatever is not shown is not a person's.
pub(crate) async fn wrote_as_person(access: &mut Access) -> Result<bool> {
	if access.read_run.is_some()
		|| access.read_grant.is_some()
		|| !approval_preferences::is_person(&access.snapshot.bundle, &access.identity.subject)
	{
		return Ok(false);
	}
	Ok(AuthorizationCredential::objects()
		.filter(AuthorizationCredential::field_id().eq(access.identity.credential_id))
		.all_with_executor(&mut **access.tx)
		.await
		.map_err(FrameworkError::from)?
		.pop()
		.is_some_and(|credential| credential.parent_id.is_none()))
}
