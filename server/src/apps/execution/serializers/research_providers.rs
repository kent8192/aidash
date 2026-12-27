//! Deployment settings for Preinstalled Page reading (ADR 0187). Changes
//! take effect when the server restarts.
use reinhardt::conf::settings::profile::Profile;
use reinhardt::settings;

/// `[research_providers]` with `page_reading = true` to read pages with
/// Aidash's own page reader.
#[settings(fragment = true, section = "research_providers")]
pub struct ResearchProviderSettings {
	#[setting(default = "false")]
	pub page_reading: bool,
}

impl ResearchProviderSettings {
	/// Nothing to refuse: page reading needs no secret or terms.
	pub fn check(&self, _profile: &Profile) -> crate::Result<()> {
		Ok(())
	}
}
