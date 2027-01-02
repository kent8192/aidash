//! Workspace instructions are pinned for the life of a Run.
use crate::{Error, Result};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// The largest Workspace Instructions text, in bytes. Instructions count
/// against every request's context window and its Stable Prefix.
pub const MAX_STANDING_INSTRUCTIONS_BYTES: usize = 16_384;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StandingInstructions {
	#[serde(default, skip_serializing_if = "String::is_empty")]
	pub workspace: String,
}

impl StandingInstructions {
	/// Whether no text says anything.
	pub fn is_empty(&self) -> bool {
		self.workspace.trim().is_empty()
	}
}

/// Checks one Workspace Instructions text before it is stored.
pub fn validate_standing_text(text: &str) -> Result<()> {
	if text.len() > MAX_STANDING_INSTRUCTIONS_BYTES {
		return Err(Error::Invalid(format!(
			"instructions must be at most {MAX_STANDING_INSTRUCTIONS_BYTES} bytes"
		)));
	}
	if text.contains('\0') {
		return Err(Error::Invalid(
			"instructions must not contain NUL characters".into(),
		));
	}
	Ok(())
}

#[cfg(test)]
mod tests;
