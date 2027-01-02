//! Publication metadata bounds remain independent of persistence and HTTP.
use crate::{Error, Result};

pub fn validate_metadata(
	package_id: &str,
	author: &str,
	dependencies: usize,
	permissions: usize,
) -> Result<()> {
	if package_id.is_empty()
		|| package_id.len() > 256
		|| package_id
			.chars()
			.any(|c| c.is_whitespace() || c.is_control() || c == '*')
	{
		return Err(Error::Invalid(
			"package identifiers require 1..256 bytes without whitespace or wildcards".into(),
		));
	}
	if author.trim().is_empty() || author.len() > 256 || dependencies > 128 || permissions > 128 {
		return Err(Error::Invalid("invalid publication metadata".into()));
	}
	Ok(())
}

pub fn initial_audience(version: &crate::marketplace::Version) -> crate::marketplace::Audience {
	crate::marketplace::Audience {
		revision: 1,
		workspaces: std::collections::BTreeSet::from([version.workspace_id]),
	}
}
