//! Skill tool responses shared by HTTP, model delivery and history replay.
use super::SkillMetadata;
use crate::capabilities::operations::{FileScope, MountedFile};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct PublicSkillMetadata {
	pub skill_id: Uuid,
	pub name: String,
	pub description: String,
	pub origin: String,
	pub license: Option<String>,
}
impl From<&SkillMetadata> for PublicSkillMetadata {
	fn from(m: &SkillMetadata) -> Self {
		Self {
			skill_id: m.skill_id,
			name: m.name.clone(),
			description: m.description.clone(),
			origin: m.origin.clone(),
			license: m.license.clone(),
		}
	}
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct PublicSkillFileEntry {
	pub path: String,
	pub size: u64,
}
impl From<&MountedFile> for PublicSkillFileEntry {
	fn from(file: &MountedFile) -> Self {
		Self {
			path: file.path.clone(),
			size: file.size,
		}
	}
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SkillCorrection {
	pub field: String,
	pub requested: usize,
	pub used: usize,
}
impl SkillCorrection {
	pub fn clamped(field: &str, requested: usize, used: usize) -> Option<Self> {
		(requested != used).then(|| Self {
			field: field.into(),
			requested,
			used,
		})
	}
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SkillListOutcome {
	pub skills: Vec<PublicSkillMetadata>,
	pub next_cursor: Option<usize>,
	pub truncated: bool,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub input_correction: Option<SkillCorrection>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct PinnedSkillLoad {
	pub skill: PublicSkillMetadata,
	pub path: String,
	pub content: String,
	pub next_offset: Option<usize>,
	pub truncated: bool,
	pub files: Vec<PublicSkillFileEntry>,
}
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ReleaseSkillLoad {
	pub skill: PublicSkillMetadata,
	pub files: Vec<String>,
	pub loaded: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum SkillLoadOutcome {
	Pinned(PinnedSkillLoad),
	Release(ReleaseSkillLoad),
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SkillFileProvenance {
	pub kind: String,
	pub skill_id: Uuid,
	pub origin: String,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub encoding: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct PublicSkillFileMetadata {
	pub file_id: Uuid,
	pub path: String,
	pub size: u64,
	pub media_type: String,
	pub scope: FileScope,
	pub provenance: SkillFileProvenance,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum SkillReadOutcome {
	Text {
		skill: PublicSkillMetadata,
		path: String,
		content: String,
		next_offset: Option<usize>,
		truncated: bool,
		files: (),
		#[serde(skip_serializing_if = "Option::is_none")]
		input_correction: Option<SkillCorrection>,
		#[serde(flatten)]
		release: Option<ReleaseText>,
	},
	ReleaseBinary {
		skill: PublicSkillMetadata,
		path: String,
		encoding: String,
		truncated: bool,
	},
	PinnedBinary {
		skill: PublicSkillMetadata,
		metadata: PublicSkillFileMetadata,
		encoding: String,
		truncated: bool,
	},
}
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ReleaseText {
	pub text: String,
	pub encoding: String,
	pub offset: usize,
	pub total_chars: usize,
}

/// Public skill_read route. Old persisted routes may also contain integrity fields.
#[derive(Debug, Serialize, Deserialize)]
pub struct SkillDetailArguments {
	pub skill_id: Uuid,
	pub path: String,
	pub offset: Option<usize>,
	pub max_chars: Option<usize>,
}
