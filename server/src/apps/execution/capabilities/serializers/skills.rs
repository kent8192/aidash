use serde::{Deserialize, Serialize};

#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema, reinhardt::Validate)]
#[serde(deny_unknown_fields)]
pub struct SkillList {
	pub cursor: Option<usize>,
	pub limit: Option<usize>,
}

#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema, reinhardt::Validate)]
#[serde(transparent)]
pub struct SkillLoad {
	pub call: aidash_domain::capabilities::skills::SkillLoadCall,
}

#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema, reinhardt::Validate)]
#[serde(deny_unknown_fields)]
pub struct SkillRead {
	pub skill_id: Uuid,
	/// Leave this out: skill_id selects the Skill this Run pinned. A given digest must match it exactly.
	pub digest: Option<String>,
	pub path: String,
	/// Zero-based Unicode scalar-value position in the text file.
	pub offset: Option<usize>,
	/// Maximum scalar values; encoded-byte resource limits apply independently.
	pub max_chars: Option<usize>,
}

use uuid::Uuid;

pub use aidash_domain::capabilities::SkillAttachment;

pub use aidash_domain::capabilities::skills::SkillMetadata;
