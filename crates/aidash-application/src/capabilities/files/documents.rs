use crate::{Error, Result};
use aidash_domain::capabilities::operations::ShellRequest;
use serde::Deserialize;
use uuid::Uuid;

/// Source and output paths are relative to the Scratch Space root.
/// Content stays in the Pod and does not cross the command argument boundary.
#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Convert {
	/// The existing input file in Scratch Space.
	pub source: String,
	/// A new output file in Scratch Space. Its parent directory must exist.
	pub output: String,
	pub idempotency_key: Uuid,
	pub timeout_seconds: Option<u64>,
	pub expected_revision: i64,
}

impl Convert {
	pub(super) fn command(self, operation: &str) -> Result<ShellRequest> {
		for path in [&self.source, &self.output] {
			aidash_domain::registry::rules::validate_path(path)?;
		}
		let action = match operation {
			"document_read" => "read",
			"document_create" => "create",
			_ => {
				return Err(Error::Forbidden(
					aidash_domain::settlement::ForbiddenReason::Unspecified,
				));
			}
		};
		// POSIX quoting preserves paths containing spaces, apostrophes and shell metacharacters.
		let quote = |path: &str| format!("'{}'", path.replace('\'', "'\\''"));
		Ok(ShellRequest {
			idempotency_key: self.idempotency_key,
			command: format!(
				"python -I /opt/aidash/documents.py {action} -- {} {}",
				quote(&self.source),
				quote(&self.output),
			),
			timeout_seconds: self.timeout_seconds,
			background: false,
			notify_on_exit: false,
			expected_revision: self.expected_revision,
		})
	}
}
