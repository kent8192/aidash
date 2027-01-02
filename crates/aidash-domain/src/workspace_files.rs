//! Files that people put into a Workspace: input and reference material for its Tasks.
//!
//! Every Run of the Workspace may read them. A Run writes into its own Scratch Space and shares
//! results as Artifacts ([`crate::artifact`]), so nothing it does changes one of these files.
use crate::ids::{FileId, IdentityId, WorkspaceId};
use crate::registry::{rules::validate_path, valid_digest};
use crate::workspace::Access;
use crate::{Error, ForbiddenReason, Result};
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// What a finished upload holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FileContent {
	pub sha256: String,
	pub size_bytes: i64,
	pub media_type: String,
}

impl FileContent {
	fn validate(&self) -> Result<()> {
		if !valid_digest(&self.sha256) || self.size_bytes < 0 || !self.media_type.contains('/') {
			return Err(Error::Invalid(
				"a file has a SHA-256 digest, a size and a media type".into(),
			));
		}
		Ok(())
	}
}

/// One version of one file. A later upload adds a version and leaves this one as it is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorkspaceFile {
	pub id: FileId,
	pub version: i32,
	pub workspace_id: WorkspaceId,
	pub path: String,
	#[serde(flatten)]
	pub content: FileContent,
	pub created_by: IdentityId,
	pub created_at: DateTime<Utc>,
	/// Set on every version at once. Whatever was derived from the file goes with it.
	pub deleted_at: Option<DateTime<Utc>>,
}

impl WorkspaceFile {
	pub fn upload(
		id: FileId,
		workspace: WorkspaceId,
		to: &str,
		content: FileContent,
		by: Access,
		now: DateTime<Utc>,
	) -> Result<Self> {
		by.within(workspace)?;
		validate_path(to)?;
		content.validate()?;
		Ok(Self {
			id,
			version: 1,
			workspace_id: workspace,
			path: to.to_owned(),
			content,
			created_by: by.identity_id(),
			created_at: now,
			deleted_at: None,
		})
	}

	/// The version after this one, which has to be the newest: `seen` is the version the person
	/// changed, so that nobody overwrites an upload they never saw.
	pub fn replace(
		&self,
		seen: i32,
		content: FileContent,
		by: Access,
		now: DateTime<Utc>,
	) -> Result<Self> {
		by.within(self.workspace_id)?;
		self.require_present()?;
		content.validate()?;
		if seen != self.version {
			return Err(Error::Conflict(format!(
				"the file is at version {}, not at version {seen}",
				self.version
			)));
		}
		Ok(Self {
			version: self
				.version
				.checked_add(1)
				.ok_or_else(|| Error::Conflict("the file has too many versions".into()))?,
			content,
			created_by: by.identity_id(),
			created_at: now,
			..self.clone()
		})
	}

	pub fn delete(&mut self, by: Access, now: DateTime<Utc>) -> Result<()> {
		by.within(self.workspace_id)?;
		self.require_present()?;
		self.deleted_at = Some(now);
		Ok(())
	}

	/// A deleted file reads like one that never existed.
	pub fn require_present(&self) -> Result<()> {
		if self.deleted_at.is_none() {
			Ok(())
		} else {
			Err(Error::ForbiddenBecause(ForbiddenReason::NotVisible))
		}
	}
}
