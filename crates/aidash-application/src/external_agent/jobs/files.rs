//! Bind selected source versions to a private working directory.
use crate::{
	Error, Result,
	capabilities::{files, pod::files as scratch},
	ports::capabilities::{
		execution_pod::ManifestFile,
		files::{FileScopePort, SeatPart},
		pod_operations::PodContext,
		reconciliation::OperationReconciliationRepository,
		runner::RunnerTransport,
	},
};
use aidash_domain::{
	RunMetadata,
	capabilities::operations::{FileScope, MountedFile, reconciliation::Snapshot},
	external_agent::Material,
	registry::rules::validate_path,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest as _, Sha256};
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TransferFile {
	pub id: Uuid,
	pub path: String,
	pub digest: String,
	pub size: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResolvedMaterial {
	pub source: Material,
	pub file: TransferFile,
}

/// A Scratch Space file at the version a manifest listed. The same version always
/// gets the same ID, so an admission that runs again asks for the same files.
pub fn scratch_material(file: ManifestFile) -> Result<ResolvedMaterial> {
	let key = Sha256::digest(format!("{}\n{}", file.sha256, file.path));
	let id = Uuid::from_slice(&key[..16]).expect("16 bytes");
	at(
		Material::Scratch {
			path: file.path.clone(),
			expected_digest: file.sha256.clone(),
		},
		id,
		&file.path,
		file.sha256,
		file.size,
	)
}

fn at(
	source: Material,
	id: Uuid,
	path: &str,
	digest: String,
	size: u64,
) -> Result<ResolvedMaterial> {
	let name = path.rsplit('/').next().expect("file path");
	let path = format!("materials/{id}/{name}");
	validate_path(&path)?;
	Ok(ResolvedMaterial {
		source,
		file: TransferFile {
			id,
			path,
			digest,
			size,
		},
	})
}

pub enum MaterialPlan {
	Ready(ResolvedMaterial),
	Scratch {
		pod: Box<PodContext>,
		path: String,
		expected_digest: String,
	},
}

pub async fn prepare_material(
	scope: &mut dyn FileScopePort,
	run: &RunMetadata,
	source: Material,
) -> Result<MaterialPlan> {
	let area = scope.for_run(run).await?;
	scope.authorize(&area, "file.read").await?;
	match &source {
		Material::File {
			file_id,
			expected_digest,
		} => {
			let file = mounted(scope, run, &area, *file_id).await?;
			if &file.digest != expected_digest {
				return Err(Error::Conflict("FILE_CHANGED".into()));
			}
			Ok(MaterialPlan::Ready(at(
				source,
				file.file_id,
				&file.path,
				file.digest,
				file.size,
			)?))
		}
		Material::Attachment {
			expected_digest, ..
		}
		| Material::Drive {
			expected_digest, ..
		} => {
			let file = scope.seat_file(run, &source).await?;
			if &file.digest != expected_digest {
				return Err(Error::Conflict("FILE_CHANGED".into()));
			}
			Ok(MaterialPlan::Ready(at(
				source,
				file.id,
				&file.path,
				file.digest,
				file.size,
			)?))
		}
		Material::Scratch {
			path,
			expected_digest,
		} => {
			let pod = scope.pod(run).await?.ok_or_else(unavailable)?;
			Ok(MaterialPlan::Scratch {
				pod: Box::new(pod),
				path: path.clone(),
				expected_digest: expected_digest.clone(),
			})
		}
	}
}

pub async fn finish_material(
	outside: &mut crate::OutsideTx,
	plan: MaterialPlan,
) -> Result<ResolvedMaterial> {
	match plan {
		MaterialPlan::Ready(material) => Ok(material),
		MaterialPlan::Scratch {
			pod,
			path,
			expected_digest,
		} => {
			let file = scratch::snapshot_file(outside, &pod, &path).await?;
			if file.sha256 != expected_digest {
				return Err(Error::Conflict("FILE_CHANGED".into()));
			}
			scratch_material(file)
		}
	}
}

async fn mounted(
	scope: &mut dyn FileScopePort,
	run: &RunMetadata,
	area: &aidash_domain::capabilities::sessions::Area,
	id: Uuid,
) -> Result<aidash_domain::capabilities::operations::MountedFile> {
	let mut found = files::files(area)?
		.into_iter()
		.find(|file| file.file_id == id);
	if found.is_none() {
		let settings = files::settings(scope, run).await?;
		found = scope
			.bound_references(&settings)
			.await?
			.into_iter()
			.find(|file| file.file_id == id);
	}
	if found.is_none() {
		found = scope
			.reference_documents(run)
			.await?
			.into_iter()
			.find(|file| file.file_id == id);
	}
	let file =
		found.ok_or_else(|| Error::NotFound("External Agent material unavailable".into()))?;
	files::require_usable(scope, &file).await?;
	Ok(file)
}

pub enum MaterialPartPlan {
	Ready(Vec<u8>),
	/// A part of a stored file, to be read with no transaction open.
	Stored {
		file: Box<MountedFile>,
		offset: u64,
		limit: u64,
	},
	/// A part of a file an attachment or a Drive keeps, read the same way.
	Seat {
		tenant: String,
		digest: String,
		size: u64,
		offset: u64,
		limit: u64,
	},
	Scratch(ScratchPart),
}

/// A part of a Scratch Space file, to be read with no transaction open.
pub struct ScratchPart {
	pod: Box<PodContext>,
	path: String,
	expected_digest: String,
	size: u64,
	offset: u64,
}

pub async fn prepare_part(
	outside: &mut crate::OutsideTx,
	scope: &mut dyn FileScopePort,
	run: &RunMetadata,
	material: &ResolvedMaterial,
	offset: u64,
) -> Result<MaterialPartPlan> {
	let area = scope.for_run(run).await?;
	scope.authorize(&area, "file.read").await?;
	let size = material.file.size;
	let remaining = size.saturating_sub(offset);
	match &material.source {
		Material::File {
			file_id,
			expected_digest,
		} => {
			let file = mounted(scope, run, &area, *file_id).await?;
			if &file.digest != expected_digest || file.size != size {
				return Err(Error::Conflict("FILE_CHANGED".into()));
			}
			if remaining == 0 {
				return Ok(MaterialPartPlan::Ready(Vec::new()));
			}
			let limit = remaining.min(4 << 20);
			if file.scope == FileScope::ReferenceDocuments {
				return scope
					.reference_document_range(&file, offset, limit)
					.await
					.map(MaterialPartPlan::Ready);
			}
			Ok(MaterialPartPlan::Stored {
				file: Box::new(file),
				offset,
				limit,
			})
		}
		Material::Scratch {
			path,
			expected_digest,
		} => {
			let pod = scope
				.recheck_pod(outside, run)
				.await?
				.ok_or_else(unavailable)?;
			Ok(MaterialPartPlan::Scratch(ScratchPart {
				pod: Box::new(pod),
				path: path.clone(),
				expected_digest: expected_digest.clone(),
				size,
				offset,
			}))
		}
		Material::Attachment {
			expected_digest, ..
		}
		| Material::Drive {
			expected_digest, ..
		} => {
			let file = scope.seat_file(run, &material.source).await?;
			if &file.digest != expected_digest || file.size != size {
				return Err(Error::Conflict("FILE_CHANGED".into()));
			}
			if remaining == 0 {
				return Ok(MaterialPartPlan::Ready(Vec::new()));
			}
			let limit = remaining.min(4 << 20);
			Ok(
				match scope
					.seat_file_part(run, &material.source, offset, limit)
					.await?
				{
					SeatPart::Ready(bytes) => MaterialPartPlan::Ready(bytes),
					SeatPart::Stored {
						tenant,
						digest,
						size,
					} => MaterialPartPlan::Seat {
						tenant,
						digest,
						size,
						offset,
						limit,
					},
				},
			)
		}
	}
}

impl ScratchPart {
	pub async fn read(self, outside: &mut crate::OutsideTx) -> Result<Vec<u8>> {
		let Self {
			pod,
			path,
			expected_digest,
			size,
			offset,
		} = self;
		let remaining = size.saturating_sub(offset);
		if remaining == 0 {
			let file = scratch::snapshot_file(outside, &pod, &path).await?;
			if file.sha256 != expected_digest || file.size != size {
				return Err(Error::Conflict("FILE_CHANGED".into()));
			}
			return Ok(Vec::new());
		}
		scratch::read_part(
			outside,
			&pod,
			&ManifestFile {
				path,
				size,
				sha256: expected_digest,
			},
			offset,
		)
		.await
	}
}

pub(super) async fn upload(
	outside: &mut crate::OutsideTx,
	repository: &dyn OperationReconciliationRepository,
	runner: &dyn RunnerTransport,
	snapshot: &Snapshot,
	job_path: &str,
	materials: &[ResolvedMaterial],
) -> Result<()> {
	for material in materials {
		let file = &material.file;
		let mut digest = Sha256::new();
		let mut offset = 0;
		loop {
			let bytes = repository
				.read_external_material(outside, snapshot, material, offset)
				.await?;
			let length = bytes.len() as u64;
			if (length == 0 && offset < file.size)
				|| length > file.size - offset
				|| length > 4 << 20
			{
				return Err(Error::Conflict("FILE_CHANGED".into()));
			}
			digest.update(&bytes);
			let path = format!("{job_path}/inputs/{}?offset={offset}", file.id);
			runner
				.request(
					outside,
					"POST",
					&path,
					Some(&json!({"data": STANDARD.encode(bytes)})),
				)
				.await?;
			offset += length;
			if offset == file.size {
				break;
			}
		}
		if format!("{:x}", digest.finalize()) != file.digest {
			return Err(Error::Conflict("FILE_CHANGED".into()));
		}
	}
	Ok(())
}

fn unavailable() -> Error {
	Error::Conflict("Scratch Space is unavailable".into())
}

#[cfg(test)]
mod tests {
	use super::*;

	fn listed(path: &str, version: char) -> ManifestFile {
		serde_json::from_value(json!({
			"path": path, "size": 3, "sha256": version.to_string().repeat(64),
		}))
		.unwrap()
	}

	#[test]
	fn one_version_of_a_scratch_file_is_always_the_same_material() {
		let first = scratch_material(listed("out/a.md", 'a')).unwrap();
		let again = scratch_material(listed("out/a.md", 'a')).unwrap();
		assert_eq!(first.file.id, again.file.id);
		assert_eq!(first.file.path, again.file.path);
		assert!(first.file.path.ends_with("/a.md"), "{}", first.file.path);
		for other in [listed("out/a.md", 'b'), listed("in/a.md", 'a')] {
			let other = scratch_material(other).unwrap();
			assert_ne!(first.file.id, other.file.id);
			assert_ne!(first.file.path, other.file.path);
		}
	}
}
