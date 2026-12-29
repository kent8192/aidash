//! How long a sign-in provider's word about an account stays good.
use chrono::{DateTime, Duration, Utc};
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DashboardStatusFailure {
	Forbidden,
	Unavailable,
}
pub type IdentityValidity = (String, Option<DateTime<Utc>>, Option<DateTime<Utc>>);
/// Only an issuer that reports Account Status has a freshness deadline; an
/// OIDC issuer reports none, so its identity is valid until disabled.
pub fn dashboard_status(
	validity: Option<IdentityValidity>,
	now: DateTime<Utc>,
	reports_status: impl Fn(&str) -> bool,
) -> Result<(), DashboardStatusFailure> {
	let Some((issuer, Some(last_valid_at), None)) = validity else {
		return Err(DashboardStatusFailure::Forbidden);
	};
	if reports_status(&issuer) && last_valid_at <= now - Duration::minutes(15) {
		return Err(DashboardStatusFailure::Unavailable);
	}
	Ok(())
}
#[cfg(test)]
mod tests;
