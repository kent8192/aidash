//! Where a Plugin copy came from. Whatever the source is, it names one copy for good, and the copy
//! is loaded, checked and pinned in the same way (ADR 0289).
use super::{AgentPluginRef, PluginFile, load, tree_digest};
use crate::artifact::{Artifact, ArtifactFile, ArtifactVersionRef};
use crate::ids::{ArtifactId, TenantId, WorkspaceId};
use crate::registry::rules::valid_digest;
use crate::workspace::Access;
use crate::{Error, ForbiddenReason, Result};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
#[cfg(test)]
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fmt;
use uuid::Uuid;

const GITHUB: &str = "https://github.com/";
const SKILL_ORIGIN_LIMIT: usize = 2048;
pub(super) const SKILL_ORIGIN_SEGMENT: &str = "/skills/";
const MAX_SKILL_DIRECTORY: usize = 64;
/// The longest source for which every Skill origin still fits a direct Skill's origin limit.
pub const MAX_SOURCE_BYTES: usize =
	SKILL_ORIGIN_LIMIT - SKILL_ORIGIN_SEGMENT.len() - MAX_SKILL_DIRECTORY;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum PluginSource {
	/// A directory of a public repository at one commit:
	/// `https://github.com/{owner}/{repository}/tree/{commit}[/{path}]`.
	Github { url: String },
	/// One version of an entry of the Marketplace.
	Marketplace { plugin_id: Uuid, version: String },
	/// One published version of an Artifact. A Run tests it in its Workspace; into the Tenant
	/// Registry it comes as a [`PromotedArtifact`].
	Artifact {
		artifact_id: ArtifactId,
		version: i32,
	},
	/// Files that an Administrator wrote with the Tenant Configurator. `digest` is the one of the
	/// package: the files are nowhere but in the Registry, so the same files are the same source.
	Authored { digest: String },
}

impl PluginSource {
	pub fn authored(files: &[PluginFile]) -> Self {
		Self::Authored {
			digest: tree_digest(files),
		}
	}

	/// The package that `artifact` holds, to whoever is in `workspace`. `files` have to be exactly
	/// the ones it was published with: a file that was lost or changed on the way is no part of
	/// that version.
	pub fn of_artifact(
		workspace: WorkspaceId,
		artifact: &Artifact,
		files: &[PluginFile],
	) -> Result<Self> {
		if artifact.workspace_id != workspace {
			return Err(Error::ForbiddenBecause(ForbiddenReason::NotVisible));
		}
		let published = artifact.files_manifest.as_deref().ok_or_else(|| {
			invalid("the Artifact is a single file; a Plugin is a directory of files")
		})?;
		let mut expected: BTreeMap<&str, (&str, i64)> = published
			.iter()
			.map(|f: &ArtifactFile| (f.path.as_str(), (f.sha256.as_str(), f.size_bytes)))
			.collect();
		let has_all = !files.is_empty()
			&& published.len() == expected.len()
			&& files.len() == expected.len()
			&& files.iter().all(|file| {
				expected
					.remove(file.path.as_str())
					.is_some_and(|(hash, size)| {
						hash.strip_prefix("sha256:").unwrap_or(hash)
							== crate::digest::raw_hex_sha256(&file.bytes)
							&& size == file.bytes.len() as i64
					})
			});
		if !has_all {
			return Err(invalid(
				"the files are not the ones this version was published with",
			));
		}
		let ArtifactVersionRef {
			artifact_id,
			version,
		} = artifact.reference();
		Ok(Self::Artifact {
			artifact_id,
			version,
		})
	}

	pub fn validate(&self) -> Result<()> {
		match self {
			Self::Github { url } if !is_pinned(url) || url.len() > MAX_SOURCE_BYTES => {
				Err(invalid(&format!(
					"a GitHub source is a directory at one commit, {GITHUB}OWNER/REPOSITORY/tree/COMMIT, of at most {MAX_SOURCE_BYTES} bytes; its names hold letters, digits, '.', '_' and '-'"
				)))
			}
			Self::Marketplace { version, .. }
				if version.len() > 128 || semver::Version::parse(version).is_err() =>
			{
				Err(invalid("a Marketplace source names a semantic version"))
			}
			Self::Artifact { version, .. } if *version < 1 => {
				Err(invalid("Artifact versions start at 1"))
			}
			Self::Authored { digest } if !valid_digest(digest) => Err(invalid(
				"an authored source is sha256: and 64 lowercase hex digits",
			)),
			Self::Github { .. }
			| Self::Marketplace { .. }
			| Self::Artifact { .. }
			| Self::Authored { .. } => Ok(()),
		}
	}
}

/// An Artifact version that an Administrator takes into the Tenant Registry.
///
/// The Registry keeps a copy of the files under their digest. From then on every Workspace uses the
/// copy, and nobody reads the Artifact, its Task or its Workspace again (ADR 0289).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromotedArtifact {
	tenant_id: TenantId,
	package: AgentPluginRef,
}

impl PromotedArtifact {
	/// The Registry shows the package to the whole Tenant. So `by` administrates the Tenant and is
	/// in the Workspace of the Artifact as well.
	pub fn copy(by: Access, artifact: &Artifact, files: &[PluginFile]) -> Result<Self> {
		by.require_administrator(artifact.workspace_id)?;
		let source = PluginSource::of_artifact(artifact.workspace_id, artifact, files)?;
		Ok(Self {
			tenant_id: by.tenant().tenant_id(),
			package: AgentPluginRef::of(&load(files)?, &source),
		})
	}

	/// What the copied files are kept under.
	pub fn digest(&self) -> &str {
		&self.package.digest
	}

	/// The package for the Registry of `tenant`, which is the Artifact's own.
	pub(super) fn into_package(self, tenant: TenantId) -> Result<AgentPluginRef> {
		if self.tenant_id == tenant {
			Ok(self.package)
		} else {
			Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope))
		}
	}
}

/// As the origin of a Skill shows it.
impl fmt::Display for PluginSource {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Github { url } => f.write_str(url),
			Self::Marketplace { plugin_id, version } => {
				write!(f, "marketplace://{plugin_id}/{version}")
			}
			Self::Artifact {
				artifact_id,
				version,
			} => write!(f, "artifact://{artifact_id}/{version}"),
			Self::Authored { digest } => write!(f, "authored://{digest}"),
		}
	}
}

/// A branch or a tag moves; a commit does not. Whoever fetches the package reads the same parts from
/// the URL as this does, because the URL is in its normal form and holds no escapes.
fn is_pinned(url: &str) -> bool {
	let Some(rest) = url.strip_prefix(GITHUB) else {
		return false;
	};
	if url::Url::parse(url).map(String::from).as_deref() != Ok(url) {
		return false;
	}
	let mut segments = rest.split('/');
	let mut name = || segments.next().is_some_and(is_segment);
	name()
		&& name()
		&& segments.next() == Some("tree")
		&& segments.next().is_some_and(is_commit)
		&& segments.all(is_segment)
}

fn is_segment(segment: &str) -> bool {
	!matches!(segment, "" | "." | "..")
		&& segment
			.bytes()
			.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn is_commit(segment: &str) -> bool {
	segment.len() == 40
		&& segment
			.bytes()
			.all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub(super) fn invalid(reason: &str) -> Error {
	Error::Invalid(format!("AGENT_PLUGIN_INVALID: {reason}"))
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::agent_plugin::PLUGIN_SCHEMA;
	use crate::ids::{ExecutionGeneration, RunId, TaskId};
	use chrono::DateTime;
	use rstest::rstest;

	#[rstest]
	#[case::stored_bytes("")]
	#[case::prefixed("sha256:")]
	fn artifact_plugin_requires_every_published_file_exactly_once(#[case] prefix: &str) {
		let mut files = [
			PluginFile {
				path: "plugin.json".into(),
				bytes: format!(r#"{{"$schema":"{PLUGIN_SCHEMA}","name":"demo"}}"#).into_bytes(),
			},
			PluginFile {
				path: "README.md".into(),
				bytes: b"Demo\n".to_vec(),
			},
		];
		let workspace = WorkspaceId::new(Uuid::from_u128(1));
		let artifact = Artifact {
			id: ArtifactId::new(Uuid::from_u128(2)),
			workspace_id: workspace,
			task_id: TaskId::new(Uuid::from_u128(3)),
			name: "demo".into(),
			version: 4,
			sha256: tree_digest(&files),
			size_bytes: files.iter().map(|f| f.bytes.len() as i64).sum(),
			storage_key: "demo/4".into(),
			media_type: "application/zip".into(),
			author_run_id: RunId::new(Uuid::from_u128(4)),
			author_generation: ExecutionGeneration::FIRST,
			input_version: None,
			completed_range: None,
			files_manifest: Some(
				files
					.iter()
					.map(|file| ArtifactFile {
						path: file.path.clone(),
						sha256: format!("{prefix}{:x}", Sha256::digest(&file.bytes)),
						size_bytes: file.bytes.len() as i64,
					})
					.collect(),
			),
			created_at: DateTime::UNIX_EPOCH,
		};

		files.reverse();
		assert_eq!(
			PluginSource::of_artifact(workspace, &artifact, &files).unwrap(),
			PluginSource::Artifact {
				artifact_id: artifact.id,
				version: 4
			}
		);
		files[0].bytes[0] = b'd';
		assert!(PluginSource::of_artifact(workspace, &artifact, &files).is_err());
		files[0] = files[1].clone();
		assert!(PluginSource::of_artifact(workspace, &artifact, &files).is_err());
	}
}
