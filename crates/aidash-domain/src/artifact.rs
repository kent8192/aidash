//! What a Run publishes: immutable versions that every peer can use, whoever is still there
//! (ADR 0285).
//!
//! A Run's own files stay in its Scratch Space until it publishes them. Publishing neither ends the
//! Run nor asks for a judgment.
use crate::ids::{ArtifactId, ClaimGeneration, ExecutionGeneration, RunId, TaskId, WorkspaceId};
use crate::registry::valid_digest;
use crate::task::{RunAuthority, Task, TaskRun};
use crate::text::refusals;
use crate::work_claims::WorkClaim;
use crate::{Error, Result};
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

const MAX_NAME_CHARS: usize = 200;
const MAX_FILES: usize = 10_000;

refusals! {
	/// Why nothing was published.
	pub enum ArtifactRefusal {
		NotFound => (
			"artifact_not_found", FailsAgain,
			"This version of the Artifact does not exist in the Task."
		),
	}
}

/// One exact version. A name or a later draft never stands for it.
#[derive(
	Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(deny_unknown_fields)]
pub struct ArtifactVersionRef {
	pub artifact_id: ArtifactId,
	pub version: i32,
}

/// The units of one input that a version covers, both ends included.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawRange")]
pub struct CompletedRange {
	/// What is counted, such as `page`.
	unit: String,
	from: u64,
	through: u64,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "CompletedRange")]
struct RawRange {
	unit: String,
	from: u64,
	through: u64,
}

impl TryFrom<RawRange> for CompletedRange {
	type Error = Error;

	fn try_from(raw: RawRange) -> Result<Self> {
		Self::new(raw.unit, raw.from, raw.through)
	}
}

impl CompletedRange {
	pub fn new(unit: impl Into<String>, from: u64, through: u64) -> Result<Self> {
		let unit = unit.into();
		if unit.trim().is_empty() || unit.len() > 64 || from > through {
			return Err(Error::Invalid(
				"a completed range names its unit and does not end before it starts".into(),
			));
		}
		Ok(Self {
			unit,
			from,
			through,
		})
	}

	pub fn unit(&self) -> &str {
		&self.unit
	}

	pub fn from(&self) -> u64 {
		self.from
	}

	pub fn through(&self) -> u64 {
		self.through
	}

	/// What is left of this range once `published` versions of the same input are taken out, in
	/// order. A successor starts with the first of them and recomputes nothing.
	pub fn remaining(&self, input_version: &str, published: &[Artifact]) -> Vec<Self> {
		let mut done: Vec<(u64, u64)> = published
			.iter()
			.filter(|a| a.input_version.as_deref() == Some(input_version))
			.filter_map(|a| a.completed_range.as_ref())
			.filter(|r| r.unit == self.unit)
			.map(|r| (r.from, r.through))
			.collect();
		done.sort_unstable();
		let mut open = Vec::new();
		let mut next = Some(self.from);
		for (from, through) in done {
			let Some(start) = next.filter(|&start| start <= self.through) else {
				break;
			};
			if from > start {
				open.push((start, (from - 1).min(self.through)));
			}
			if through >= start {
				next = through.checked_add(1);
			}
		}
		if let Some(start) = next.filter(|&start| start <= self.through) {
			open.push((start, self.through));
		}
		open.into_iter()
			.map(|(from, through)| Self {
				unit: self.unit.clone(),
				from,
				through,
			})
			.collect()
	}
}

/// One file of a version that has several.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ArtifactFile {
	pub path: String,
	pub sha256: String,
	pub size_bytes: i64,
}

/// A published version. It has no method that changes it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Artifact {
	pub id: ArtifactId,
	pub workspace_id: WorkspaceId,
	pub task_id: TaskId,
	pub name: String,
	pub version: i32,
	pub sha256: String,
	pub size_bytes: i64,
	pub storage_key: String,
	pub media_type: String,
	pub author_run_id: RunId,
	/// The execution generation that published it.
	pub author_generation: ExecutionGeneration,
	/// Which version of the input it was made from.
	pub input_version: Option<String>,
	pub completed_range: Option<CompletedRange>,
	pub files_manifest: Option<Vec<ArtifactFile>>,
	pub created_at: DateTime<Utc>,
}

/// What a Run publishes.
#[derive(Debug, Clone)]
pub struct NewArtifact {
	pub id: ArtifactId,
	pub name: String,
	pub sha256: String,
	pub size_bytes: i64,
	pub storage_key: String,
	pub media_type: String,
	pub input_version: Option<String>,
	pub completed_range: Option<CompletedRange>,
	pub files_manifest: Option<Vec<ArtifactFile>>,
}

impl NewArtifact {
	fn validate(&self) -> Result<()> {
		let refuse = |why: &str| Err(Error::Invalid(why.into()));
		if self.name.trim().is_empty()
			|| self.name.chars().count() > MAX_NAME_CHARS
			|| self.name.chars().any(char::is_control)
		{
			return refuse("an Artifact name has 1 to 200 printable characters");
		}
		if !valid_digest(&self.sha256) || self.size_bytes < 0 {
			return refuse("an Artifact names the SHA-256 digest and the size of its content");
		}
		if self.storage_key.is_empty() || self.media_type.is_empty() {
			return refuse("an Artifact names its stored content and media type");
		}
		// Without the input it was made from, a range tells a successor nothing.
		if self.completed_range.is_some() && self.input_version.is_none() {
			return refuse("a completed range names the version of its input");
		}
		if let Some(files) = &self.files_manifest {
			let paths: BTreeSet<&str> = files.iter().map(|f| f.path.as_str()).collect();
			if files.is_empty()
				|| files.len() > MAX_FILES
				|| paths.len() != files.len()
				|| files.iter().any(|f| {
					!valid_digest(&f.sha256)
						|| f.size_bytes < 0
						|| crate::registry::rules::validate_path(&f.path).is_err()
				}) {
				return refuse("an Artifact lists 1 to 10000 files, each once with its digest");
			}
		}
		Ok(())
	}
}

impl Artifact {
	/// Publish the next version. `newest` is the newest one of the same Artifact, if there is one.
	///
	/// `under` is the Work Claim this result is about, with the generation the author holds. A
	/// result that comes after the claim moved on is refused, so it cannot replace a successor's.
	pub fn publish(
		new: NewArtifact,
		newest: Option<&Self>,
		task: &Task,
		author: &TaskRun,
		authority: &RunAuthority,
		under: Option<(&WorkClaim, ClaimGeneration)>,
		now: DateTime<Utc>,
	) -> Result<Self> {
		task.require_open()?;
		author.admits_work_on(task.workspace_id, task.id, authority, now)?;
		if let Some((claim, generation)) = under {
			author.admits_work_on(claim.workspace_id, claim.resource.task_id, authority, now)?;
			claim.authorizes(author.id, generation, now)?;
		}
		new.validate()?;
		let version = match newest {
			None => 1,
			Some(newest) => {
				if newest.id != new.id
					|| newest.task_id != task.id
					|| newest.workspace_id != task.workspace_id
				{
					return Err(ArtifactRefusal::NotFound.into());
				}
				newest
					.version
					.checked_add(1)
					.ok_or_else(|| Error::Conflict("the Artifact has too many versions".into()))?
			}
		};
		Ok(Self {
			id: new.id,
			workspace_id: task.workspace_id,
			task_id: task.id,
			name: new.name,
			version,
			sha256: new.sha256,
			size_bytes: new.size_bytes,
			storage_key: new.storage_key,
			media_type: new.media_type,
			author_run_id: author.id,
			author_generation: authority.generation,
			input_version: new.input_version,
			completed_range: new.completed_range,
			files_manifest: new.files_manifest,
			created_at: now,
		})
	}

	pub fn reference(&self) -> ArtifactVersionRef {
		ArtifactVersionRef {
			artifact_id: self.id,
			version: self.version,
		}
	}
}

/// Every reference names a published version of `task`.
pub(crate) fn require_published(
	references: &[ArtifactVersionRef],
	task: &Task,
	published: &[Artifact],
) -> std::result::Result<(), ArtifactRefusal> {
	let known = |reference: &ArtifactVersionRef| {
		published.iter().any(|a| {
			a.workspace_id == task.workspace_id
				&& a.task_id == task.id
				&& a.reference() == *reference
		})
	};
	if references.iter().all(known) {
		Ok(())
	} else {
		Err(ArtifactRefusal::NotFound)
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use rstest::rstest;
	use uuid::Uuid;

	fn published(input: &str, unit: &str, from: u64, through: u64) -> Artifact {
		Artifact {
			id: ArtifactId::new(Uuid::from_u128(1)),
			workspace_id: WorkspaceId::new(Uuid::from_u128(2)),
			task_id: TaskId::new(Uuid::from_u128(3)),
			name: "pages".into(),
			version: 1,
			sha256: String::new(),
			size_bytes: 0,
			storage_key: String::new(),
			media_type: String::new(),
			author_run_id: RunId::new(Uuid::from_u128(4)),
			author_generation: ExecutionGeneration::FIRST,
			input_version: Some(input.into()),
			completed_range: Some(CompletedRange::new(unit, from, through).unwrap()),
			files_manifest: None,
			created_at: DateTime::UNIX_EPOCH,
		}
	}

	#[rstest]
	#[case::nothing(&[], &[(1, 45)])]
	#[case::from_the_start(&[(1, 20)], &[(21, 45)])]
	#[case::a_gap(&[(30, 45), (1, 20)], &[(21, 29)])]
	#[case::overlapping(&[(1, 20), (10, 30)], &[(31, 45)])]
	#[case::one_inside_another(&[(1, 30), (5, 6)], &[(31, 45)])]
	#[case::beyond_the_end(&[(40, 90)], &[(1, 39)])]
	#[case::all_of_it(&[(1, 45)], &[])]
	fn what_is_left_starts_at_the_first_unpublished_unit(
		#[case] done: &[(u64, u64)],
		#[case] expected: &[(u64, u64)],
	) {
		let whole = CompletedRange::new("page", 1, 45).unwrap();
		let published: Vec<Artifact> = done
			.iter()
			.map(|&(from, through)| published("book@1", "page", from, through))
			.collect();
		let left: Vec<(u64, u64)> = whole
			.remaining("book@1", &published)
			.iter()
			.map(|r| (r.from(), r.through()))
			.collect();
		assert_eq!(left, expected);
	}

	#[test]
	fn a_range_of_another_input_or_unit_finishes_nothing() {
		let whole = CompletedRange::new("page", 1, 9).unwrap();
		let others = [
			published("book@2", "page", 1, 9),
			published("book@1", "chapter", 1, 9),
		];
		assert_eq!(
			whole.remaining("book@1", &others),
			std::slice::from_ref(&whole)
		);
	}

	#[test]
	fn the_last_possible_unit_does_not_overflow() {
		let whole = CompletedRange::new("byte", 0, u64::MAX).unwrap();
		let all = [published("book@1", "byte", 0, u64::MAX)];
		assert!(whole.remaining("book@1", &all).is_empty());
	}
}
