//! A person's time zone (#1867).
use crate::Result;

/// The zone of a person who has not chosen one.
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

/// A person's effective zone: their own, else [`FALLBACK`].
pub fn effective(own: Option<&str>) -> &str {
	own.unwrap_or(FALLBACK)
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
	fn a_person_without_a_zone_reads_utc() {
		assert_eq!(effective(Some("Asia/Tokyo")), "Asia/Tokyo");
		assert_eq!(effective(None), "UTC");
	}
}
