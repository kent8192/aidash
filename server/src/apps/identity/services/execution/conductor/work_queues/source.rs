//! The items a `queue_enqueue` source names, read from the submitting Run's own
//! Task Layer.
//!
//! A Feeder writes a manifest and submits it in the same turn, before anything
//! folds into the Space Base. Its Pod is read here, before the transaction that
//! admits the wave opens, so no lock is held while the Runner answers. Sources
//! a Topology declares have no submitter and stay on the Space Base.
use super::*;
use crate::apps::{
	execution::{models::subnodes::SubnodeOperationReceipt, repositories::operations::pods},
	identity::services::execution::WorkerAuthority,
};
use aidash_application::{
	OutsideTx,
	capabilities::pod::files as scratch,
	ports::capabilities::{
		execution_pod::{FileManifestRequest, ManifestFile},
		pod_operations::PodContext,
	},
};
use aidash_domain::coordination::call::CallRefusal;

/// Files one Runner listing page holds.
const PAGE_FILES: u32 = 800;
/// The most files a glob looks through.
const LISTED_FILES: usize = 100_000;

/// Read the files `input` names from `run`'s Pod. `None` when the call lists
/// its items itself, or when it already has a receipt: a replay answers from
/// that receipt even if the Feeder has changed its files since.
pub(in super::super) async fn submitted(
	authority: &WorkerAuthority,
	outside: &mut OutsideTx,
	store: &Store,
	run: &Run,
	input: &Value,
	key: &str,
) -> Result<Option<Vec<QueueItemSpec>>> {
	if input.get("items").is_some_and(|items| !items.is_null()) {
		return Ok(None);
	}
	let Some(source) = input.get("source").filter(|source| !source.is_null()) else {
		return Ok(None);
	};
	let source: QueueSource = serde_json::from_value(source.clone())?;
	if matches!(source, QueueSource::Items { .. }) {
		return Ok(None);
	}
	let mut call = authority.call(outside).await?;
	let read = async {
		let access = call.access_mut()?;
		let tenant = access.identity.tenant.clone();
		if SubnodeOperationReceipt::replay(
			&mut **access.tx,
			&tenant,
			run.id,
			&format!("{}:{key}", run.id),
			&crate::registry::digest(&json!(["queue_enqueue", input])),
		)
		.await?
		.is_some()
		{
			return Ok(None);
		}
		let pod = authority
			.task_pod(outside, store, &mut call, run)
			.await?
			.ok_or_else(|| Error::Conflict("Scratch Space Execution Pod is unavailable".into()))?;
		let (items, _visibility) = authority
			.without_pod_file_authority(
				outside,
				&mut call,
				store,
				|| Error::ForbiddenBecause(aidash_domain::ForbiddenReason::PolicyDenied),
				async |outside| Ok(self::read(outside, &pod, &source).await),
			)
			.await?;
		// The Run may have moved to another Space or Pod while the Runner answered.
		pods::recheck_attachment_space(store, call.access_mut()?, &run.metadata(), &pod).await?;
		items.map(Some)
	}
	.await;
	call.end(read).await
}

async fn read(
	outside: &mut OutsideTx,
	pod: &PodContext,
	source: &QueueSource,
) -> Result<Vec<QueueItemSpec>> {
	match source {
		QueueSource::Items { items } => listed_items(items),
		QueueSource::Glob { glob } => {
			// Refuse a bad pattern before listing the Layer for it.
			compile_glob(glob)?;
			let files = list(outside, pod, ".").await?;
			glob_items(glob, || files.iter().map(|file| file.path.as_str()))
		}
		QueueSource::ManifestPath { manifest_path } => {
			let path = work_relative(manifest_path);
			aidash_domain::registry::rules::validate_path(path)
				.map_err(aidash_application::Error::from)?;
			let found = list(outside, pod, path)
				.await?
				.into_iter()
				.find(|file| file.path == path);
			let Some(file) = found else {
				let files = list(outside, pod, ".").await?;
				return Err(manifest_missing(
					manifest_path,
					files.iter().map(|file| file.path.as_str()),
				));
			};
			if file.size > MAX_MANIFEST_BYTES {
				return Err(manifest_too_large());
			}
			let (_, bytes) = scratch::read_snapshot(outside, pod, path, MAX_MANIFEST_BYTES).await?;
			manifest_items(&bytes)
		}
	}
}

/// Every file at or below `root`; none when it does not exist. Files that
/// `.gitignore` leaves out of the Space Base are left out here too.
async fn list(outside: &mut OutsideTx, pod: &PodContext, root: &str) -> Result<Vec<ManifestFile>> {
	let mut request = FileManifestRequest {
		scratch_space_id: pod.scratch_space_id().to_owned(),
		root: root.to_owned(),
		ignore_files: if root == "." {
			aidash_domain::capabilities::files::default_ignore_files()
		} else {
			Vec::new()
		},
		include: Vec::new(),
		exclude: Vec::new(),
		max_files: Some(PAGE_FILES),
		after: Some(String::new()),
		missing_ok: true,
	};
	let mut found = Vec::new();
	loop {
		let page = scratch::manifest_page(outside, pod, &request).await?;
		let next = page.files.last().map(|file| file.path.clone());
		found.extend(page.files);
		if found.len() > LISTED_FILES {
			return Err(Error::ToolRefused(
				CallRefusal::SourceListsTooManyFiles {
					limit: LISTED_FILES as u64,
				}
				.refused(),
			));
		}
		if !page.truncated {
			return Ok(found);
		}
		if next.is_none() || next == request.after {
			return Err(Error::Conflict(
				"Execution Pod manifest cursor did not advance".into(),
			));
		}
		request.after = next;
	}
}
