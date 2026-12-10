//! Bind selected source versions to a private working directory.
use crate::{
	Error, Result,
	capabilities::{files, pod::files as scratch},
	ports::capabilities::{files::FileScopePort, reconciliation::OperationReconciliationScope},
};
use aidash_domain::{RunMetadata, external_agent::Material, registry::rules::validate_path};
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

#[derive(Debug, Serialize, Deserialize)]
pub struct ResolvedMaterial {
	pub source: Material,
	pub file: TransferFile,
}

pub async fn resolve(
	scope: &mut dyn FileScopePort,
	run: &RunMetadata,
	source: Material,
) -> Result<ResolvedMaterial> {
	let area = scope.for_run(run).await?;
	scope.authorize(&area, "file.read").await?;
	let (id, path, digest, size) = match &source {
		Material::File {
			file_id,
			expected_digest,
		} => {
			let file = mounted(scope, run, &area, *file_id).await?;
			if &file.digest != expected_digest {
				return Err(Error::Conflict("FILE_CHANGED".into()));
			}
			(file.file_id, file.path, file.digest, file.size)
		}
		Material::Scratch {
			path,
			expected_digest,
		} => {
			let pod = scope.pod(run).await?.ok_or_else(unavailable)?;
			let file = scratch::snapshot_file(&pod, path).await?;
			if &file.sha256 != expected_digest {
				return Err(Error::Conflict("FILE_CHANGED".into()));
			}
			(Uuid::new_v4(), file.path, file.sha256, file.size)
		}
	};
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

pub async fn read_part(
	scope: &mut dyn FileScopePort,
	run: &RunMetadata,
	material: &ResolvedMaterial,
	offset: u64,
) -> Result<Vec<u8>> {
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
				return Ok(Vec::new());
			}
			let limit = remaining.min(4 << 20);
			if file.scope == aidash_domain::capabilities::operations::FileScope::ReferenceDocuments
			{
				scope.reference_document_range(&file, offset, limit).await
			} else {
				scope
					.open_ranges(&file)
					.await?
					.read_range(offset, limit)
					.await
			}
		}
		Material::Scratch {
			path,
			expected_digest,
		} => {
			let pod = scope.recheck_pod(run).await?.ok_or_else(unavailable)?;
			if remaining == 0 {
				let file = scratch::snapshot_file(&pod, path).await?;
				if file.sha256 != *expected_digest || file.size != size {
					return Err(Error::Conflict("FILE_CHANGED".into()));
				}
				return Ok(Vec::new());
			}
			scratch::read_part(
				&pod,
				&crate::ports::capabilities::execution_pod::ManifestFile {
					path: path.clone(),
					size,
					sha256: expected_digest.clone(),
				},
				offset,
			)
			.await
		}
	}
}

pub(super) async fn upload(
	scope: &mut dyn OperationReconciliationScope,
	job_path: &str,
	materials: &[ResolvedMaterial],
) -> Result<()> {
	for material in materials {
		let file = &material.file;
		let mut digest = Sha256::new();
		let mut offset = 0;
		loop {
			let bytes = scope.read_external_material(material, offset).await?;
			let length = bytes.len() as u64;
			if (length == 0 && offset < file.size)
				|| length > file.size - offset
				|| length > 4 << 20
			{
				return Err(Error::Conflict("FILE_CHANGED".into()));
			}
			digest.update(&bytes);
			let path = format!("{job_path}/inputs/{}?offset={offset}", file.id);
			scope
				.request("POST", &path, Some(json!({"data": STANDARD.encode(bytes)})))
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
