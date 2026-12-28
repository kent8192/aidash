//! A person's time zone and a Tenant's default time zone (#1867).
use crate::Result;

/// The zone of a Tenant whose default nobody has set and whose creator's
/// zone is not known.
pub const FALLBACK: &str = "UTC";

/// An IANA time zone name, such as `Asia/Tokyo`, checked against the same
/// database as Duty time triggers and kept in its canonical spelling.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimeZoneName(String);

impl TimeZoneName {
	pub fn parse(name: &str) -> Result<Self> {
		let zone = crate::duties::cron::time_zone(name.trim())?;
		Ok(Self(zone.name().to_owned()))
	}

	pub fn as_str(&self) -> &str {
		&self.0
	}

	pub fn into_string(self) -> String {
		self.0
	}
}

/// A Tenant's default zone: the one stored, else [`FALLBACK`].
pub fn tenant_default(stored: Option<&str>) -> &str {
	stored.unwrap_or(FALLBACK)
}

/// A person's effective zone: their own, else the Tenant's default.
pub fn effective<'a>(own: Option<&'a str>, tenant_stored: Option<&'a str>) -> &'a str {
	own.unwrap_or_else(|| tenant_default(tenant_stored))
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn parse_accepts_iana_names_and_trims() {
		assert_eq!(
			TimeZoneName::parse(" Asia/Tokyo ").unwrap().as_str(),
			"Asia/Tokyo"
		);
		assert_eq!(TimeZoneName::parse("UTC").unwrap().as_str(), "UTC");
	}

	#[test]
	fn parse_refuses_unknown_and_empty_names() {
		assert!(TimeZoneName::parse("Mars/Olympus").is_err());
		assert!(TimeZoneName::parse("").is_err());
		assert!(TimeZoneName::parse("+09:00").is_err());
	}

	#[test]
	fn effective_prefers_own_then_tenant_then_utc() {
		assert_eq!(
			effective(Some("Asia/Tokyo"), Some("Europe/Paris")),
			"Asia/Tokyo"
		);
		assert_eq!(effective(None, Some("Europe/Paris")), "Europe/Paris");
		assert_eq!(effective(None, None), "UTC");
	}
}
