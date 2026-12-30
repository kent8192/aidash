//! Where the texts of a step came from, as far as people can take it back.
use super::*;
use crate::artifact::ArtifactVersionRef;
use crate::ids::FileId;
use std::{collections::BTreeSet, fmt, str::FromStr};

/// Something that participants share and people can withdraw or delete. It is written as
/// `artifact:<id>:<version>` or `file:<id>`, which is also what the store looks for.
///
/// `taken_in` stands for all that the Run has a copy of. A command reads copies under any name, so
/// nothing in it tells which of them.
#[derive(
	Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, serde::Deserialize,
)]
#[serde(try_from = "String", into = "String")]
pub enum SharedSource {
	Artifact(ArtifactVersionRef),
	File(FileId),
	TakenIn,
}

impl SharedSource {
	/// Those that the facts of a step name. A call can name a File and an Artifact and gets only
	/// one of them, so both count.
	pub fn named_in(payload: &Map<String, Value>) -> BTreeSet<Self> {
		let id = |key| payload.get(key).and_then(Value::as_str);
		let file = id("file_id").and_then(|id| id.parse().ok());
		let version = payload.get("version").and_then(Value::as_i64);
		let artifact = id("artifact_id").and_then(|id| {
			Some(ArtifactVersionRef {
				artifact_id: id.parse().ok()?,
				version: version?.try_into().ok()?,
			})
		});
		let file = file.map(Self::File);
		file.into_iter()
			.chain(artifact.map(Self::Artifact))
			.collect()
	}
}

impl fmt::Display for SharedSource {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Artifact(version) => {
				write!(f, "artifact:{}:{}", version.artifact_id, version.version)
			}
			Self::File(id) => write!(f, "file:{id}"),
			Self::TakenIn => f.write_str("taken_in"),
		}
	}
}

impl From<SharedSource> for String {
	fn from(source: SharedSource) -> Self {
		source.to_string()
	}
}

impl FromStr for SharedSource {
	type Err = Error;

	fn from_str(text: &str) -> Result<Self> {
		let invalid = || Error::Invalid("invalid SharedSource".into());
		if text == "taken_in" {
			return Ok(Self::TakenIn);
		}
		if let Some(id) = text.strip_prefix("file:") {
			return Ok(Self::File(id.parse()?));
		}
		let (id, version) = text
			.strip_prefix("artifact:")
			.and_then(|version| version.split_once(':'))
			.ok_or_else(invalid)?;
		Ok(Self::Artifact(ArtifactVersionRef {
			artifact_id: id.parse()?,
			version: version.parse().map_err(|_| invalid())?,
		}))
	}
}

impl TryFrom<String> for SharedSource {
	type Error = Error;

	fn try_from(text: String) -> Result<Self> {
		text.parse()
	}
}
