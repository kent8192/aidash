//! Who may exercise a person-only control (ADR 0193).
use crate::authorization::access::Access;
use crate::{Error, Result};
use reinhardt::core::exception::Error as FrameworkError;
use reinhardt::db::orm::Model;

use crate::apps::identity::models::AuthorizationCredential;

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
		return Err(Error::Forbidden(
			aidash_domain::settlement::ForbiddenReason::Unspecified,
		));
	}
	Ok(())
}
