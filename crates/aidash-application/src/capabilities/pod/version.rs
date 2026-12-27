//! A stored tree of a Scratch Space read like a Pod (#1384 decisions 2 and 3):
//! the Space Base, or the checkpoint of a Task Layer whose Pod is not running.
//! It answers the Runner's three read routes from the manifest and the Tenant's
//! blobs, so `file_read` and `file_search` keep their results and limits. Every
//! other route is refused: nothing runs and nothing is written here.
use super::patterns::{IgnoreRules, Rule};
use crate::ports::{
	blob_store::BlobStore,
	capabilities::execution_pod::{
		ExecutionPodError, ExecutionPodErrorCode, FileChunk, FileManifestRequest,
		FileManifestResult, FileReadRequest, FileSearchRequest, FileSearchResult, ManifestFile,
	},
};
use aidash_domain::capabilities::Digest;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use std::{collections::BTreeMap, sync::Arc, time::Duration};
use tokio::io::AsyncReadExt as _;

mod search;

type Result<T> = std::result::Result<T, ExecutionPodError>;

/// How many ignore rules, and how many bytes of them, one listing takes from a
/// tree. A Task wrote them, and every Tenant shares the server that compiles
/// them.
const IGNORE_RULES: usize = 10_000;
const IGNORE_RULE_BYTES: usize = 256 << 10;
/// The Runner's limit for one file operation.
const LISTING_TIME: Duration = Duration::from_secs(30);

/// The ignore rules one listing has read, by directory.
#[derive(Default)]
struct IgnoreCache {
	directories: BTreeMap<String, IgnoreRules>,
	rules: usize,
	bytes: usize,
}

/// A file's place in a manifest: its directory's components, then its name,
/// so a directory's files come before those below it.
fn manifest_order(path: &str) -> (Vec<&str>, &str) {
	let mut parts: Vec<_> = path.split('/').collect();
	let name = parts.pop().unwrap_or_default();
	(parts, name)
}

/// The order a line search walks the files in.
fn component_order(a: &str, b: &str) -> std::cmp::Ordering {
	a.split('/').cmp(b.split('/'))
}

/// One stored file: its content digest and size.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredFile {
	pub digest: Digest,
	pub size: u64,
}

/// A read-only tree held in the Tenant's blobs.
pub struct StoredTree {
	blobs: Arc<dyn BlobStore>,
	tenant: String,
	files: BTreeMap<String, Option<StoredFile>>,
}

fn refused(message: &str) -> ExecutionPodError {
	ExecutionPodError::Remote {
		code: ExecutionPodErrorCode::InvalidRequest,
		message: message.into(),
		call: None,
	}
}

fn path_error(path: &str, code: ExecutionPodErrorCode) -> ExecutionPodError {
	ExecutionPodError::Remote {
		code,
		message: format!("Scratch Space file unavailable: {path}"),
		call: None,
	}
}

fn unavailable_metadata() -> ExecutionPodError {
	transport(crate::Error::Unavailable(
		"stored file metadata unavailable".into(),
	))
}

fn transport(error: crate::Error) -> ExecutionPodError {
	ExecutionPodError::Transport(error)
}

fn rules(patterns: &[String]) -> Result<Vec<Rule>> {
	patterns
		.iter()
		.map(|pattern| Rule::new(pattern).map_err(|_| refused("invalid glob")))
		.collect()
}

impl StoredTree {
	pub fn new(
		blobs: Arc<dyn BlobStore>,
		tenant: impl Into<String>,
		files: BTreeMap<String, StoredFile>,
	) -> Self {
		Self::from_catalogue(
			blobs,
			tenant,
			files
				.into_iter()
				.map(|(path, file)| (path, Some(file)))
				.collect(),
		)
	}

	/// Every manifest path has an entry. None denotes unavailable metadata,
	/// even for an optional listing; absence means no manifest entry at all.
	pub fn from_catalogue(
		blobs: Arc<dyn BlobStore>,
		tenant: impl Into<String>,
		files: BTreeMap<String, Option<StoredFile>>,
	) -> Self {
		Self {
			blobs,
			tenant: tenant.into(),
			files,
		}
	}

	/// The Runner rejects malformed paths and a file used as a parent directory
	/// before reporting an absent file.
	fn validate_location(&self, path: &str) -> Result<()> {
		if aidash_domain::registry::rules::validate_path(path).is_err()
			|| path.split('/').any(|part| part.len() > 255)
			|| path
				.match_indices('/')
				.any(|(end, _)| self.files.contains_key(&path[..end]))
		{
			return Err(path_error(path, ExecutionPodErrorCode::InvalidPath));
		}
		Ok(())
	}

	/// Only files are stored. A directory exists when some file lies below it.
	fn descendants(&self, root: &str) -> impl Iterator<Item = (&String, &Option<StoredFile>)> {
		let prefix = format!("{root}/");
		self.files
			.range(prefix.clone()..)
			.take_while(move |(path, _)| path.starts_with(&prefix))
	}

	/// Resolve the root before filters or a cursor can hide every entry in it.
	fn entries(&self, root: &str, missing_ok: bool) -> Result<Vec<(&String, &Option<StoredFile>)>> {
		if matches!(root, "" | ".") {
			return Ok(self.files.iter().collect());
		}
		if let Some(file) = self.files.get_key_value(root) {
			return Ok(vec![file]);
		}
		self.validate_location(root)?;
		let entries: Vec<_> = self.descendants(root).collect();
		if entries.is_empty() && !missing_ok {
			return Err(path_error(root, ExecutionPodErrorCode::FileNotFound));
		}
		Ok(entries)
	}

	async fn bytes(&self, file: &StoredFile, offset: u64, limit: u64) -> Result<Vec<u8>> {
		let end = offset.saturating_add(limit).min(file.size);
		if offset >= end {
			return Ok(Vec::new());
		}
		let mut reader = self
			.blobs
			.get(&self.tenant, file.digest, Some(offset..end))
			.await
			.map_err(transport)?
			.ok_or_else(|| refused("the stored file is no longer available"))?;
		let mut bytes = Vec::with_capacity((end - offset) as usize);
		reader.read_to_end(&mut bytes).await.map_err(|error| {
			transport(crate::Error::upstream(
				crate::upstream::Service::BlobStore,
				"read stored file",
				error,
			))
		})?;
		Ok(bytes)
	}

	pub async fn file_read(&self, request: &FileReadRequest) -> Result<FileChunk> {
		let Some(file) = self.files.get(&request.path) else {
			self.validate_location(&request.path)?;
			let code = if self.descendants(&request.path).next().is_some() {
				ExecutionPodErrorCode::InvalidPath
			} else {
				ExecutionPodErrorCode::FileNotFound
			};
			return Err(path_error(&request.path, code));
		};
		let file = file.as_ref().ok_or_else(unavailable_metadata)?;
		let offset = request.offset.unwrap_or(0).min(file.size);
		let bytes = self.bytes(file, offset, u64::from(request.limit)).await?;
		let next_offset = offset + bytes.len() as u64;
		Ok(FileChunk {
			data: STANDARD.encode(&bytes),
			size: file.size,
			next_offset,
			eof: next_offset >= file.size,
		})
	}

	/// Whether the ignore files `names`, read from each of the path's
	/// directories, leave `path` out. A rule below an ignored directory cannot
	/// bring it back.
	async fn ignored(&self, path: &str, names: &[String], cache: &mut IgnoreCache) -> Result<bool> {
		if names.is_empty() {
			return Ok(false);
		}
		let parts: Vec<_> = path.split('/').collect();
		for end in 1..=parts.len() {
			let mut ignored = false;
			for depth in 0..end {
				let directory = parts[..depth].join("/");
				if !cache.directories.contains_key(&directory) {
					let rules = self.ignore_rules(&directory, names, cache).await?;
					// The files come directory by directory, so only those
					// above this one are read again.
					cache.directories.retain(|above, _| {
						above.is_empty() || directory.starts_with(&format!("{above}/"))
					});
					cache.directories.insert(directory.clone(), rules);
				}
				let relative = parts[depth..end].join("/");
				if let Some(verdict) =
					cache.directories[&directory].verdict(&relative, end < parts.len())
				{
					ignored = verdict;
				}
			}
			if ignored {
				return Ok(true);
			}
		}
		Ok(false)
	}

	async fn ignore_rules(
		&self,
		directory: &str,
		names: &[String],
		cache: &mut IgnoreCache,
	) -> Result<IgnoreRules> {
		let mut rules = Vec::new();
		for name in names {
			let path = if directory.is_empty() {
				name.clone()
			} else {
				format!("{directory}/{name}")
			};
			let Some(file) = self.files.get(&path) else {
				continue;
			};
			let file = file.as_ref().ok_or_else(unavailable_metadata)?;
			if file.size > 1 << 20 {
				return Err(refused("ignore file exceeds limit"));
			}
			let bytes = self.bytes(file, 0, file.size).await?;
			if let Ok(text) = std::str::from_utf8(&bytes) {
				for line in IgnoreRules::lines(text) {
					cache.rules += 1;
					cache.bytes += line.len();
					if cache.rules > IGNORE_RULES || cache.bytes > IGNORE_RULE_BYTES {
						return Err(refused(
							"the ignore files hold more than 10000 rules or 256 KiB of them; list a smaller root",
						));
					}
					rules.push(line.to_owned());
				}
			}
		}
		if rules.is_empty() {
			return Ok(IgnoreRules::default());
		}
		IgnoreRules::new(&rules).map_err(|error| match error {
			regex::Error::CompiledTooBig(_) => refused("the ignore rules are too complex"),
			_ => refused("invalid ignore rule"),
		})
	}

	pub async fn file_manifest(&self, request: &FileManifestRequest) -> Result<FileManifestResult> {
		tokio::time::timeout(LISTING_TIME, self.manifest(request))
			.await
			.unwrap_or_else(|_| {
				Err(ExecutionPodError::Remote {
					code: ExecutionPodErrorCode::FileTimeLimit,
					message: "file operation exceeded its 30 s time budget".into(),
					call: None,
				})
			})
	}

	async fn manifest(&self, request: &FileManifestRequest) -> Result<FileManifestResult> {
		let include = rules(&request.include)?;
		let exclude = rules(&request.exclude)?;
		let limit = request.max_files.map_or(usize::MAX, |n| n as usize);
		let mut files = Vec::new();
		let mut truncated = false;
		let mut cache = IgnoreCache::default();
		let mut entries = self.entries(&request.root, request.missing_ok)?;
		entries.sort_by_cached_key(|(path, _)| manifest_order(path));
		let after = request.after.as_deref().map(manifest_order);
		for (seen, (path, file)) in entries.into_iter().enumerate() {
			if seen % 64 == 0 || cache.rules > 64 {
				// Matching alone never waits. Let others run, and the time limit act.
				tokio::task::yield_now().await;
			}
			if after
				.as_ref()
				.is_some_and(|after| manifest_order(path) <= *after)
			{
				continue;
			}
			let included = include.iter().any(|rule| rule.matches(path));
			if !included
				&& (path.split('/').any(|part| part == ".git")
					|| exclude.iter().any(|rule| rule.matches(path))
					|| self
						.ignored(path, &request.ignore_files, &mut cache)
						.await?)
			{
				continue;
			}
			if files.len() == limit {
				truncated = true;
				break;
			}
			let file = file.as_ref().ok_or_else(unavailable_metadata)?;
			files.push(ManifestFile {
				path: path.clone(),
				size: file.size,
				sha256: file.digest.to_string(),
			});
		}
		Ok(FileManifestResult {
			files,
			skipped_symlinks: Vec::new(),
			truncated,
		})
	}
}

#[async_trait::async_trait]
impl crate::ports::capabilities::execution_pod::ExecutionPodRuntime for StoredTree {
	async fn ensure(
		&self,
		_outside: &mut crate::OutsideTx,
		_settings: &crate::ports::capabilities::execution_pod::ExecutionPodSettings,
	) -> Result<crate::ports::capabilities::execution_pod::PodReceipt> {
		Err(refused("a stored tree has no Pod"))
	}
	async fn execute(
		&self,
		_outside: &mut crate::OutsideTx,
		_request: &crate::ports::capabilities::execution_pod::CommandRequest,
	) -> Result<crate::ports::capabilities::execution_pod::CommandResult> {
		Err(refused("a stored tree runs no commands"))
	}
	async fn result(
		&self,
		_outside: &mut crate::OutsideTx,
		_operation_id: &str,
	) -> Result<crate::ports::capabilities::execution_pod::CommandResult> {
		Err(refused("a stored tree runs no commands"))
	}
	async fn cancel_waiting(
		&self,
		_outside: &mut crate::OutsideTx,
		_scratch_space_id: &str,
		_run_id: &str,
	) -> Result<()> {
		Err(refused("a stored tree runs no commands"))
	}
	async fn backgrounds(
		&self,
		_outside: &mut crate::OutsideTx,
		_scratch_space_id: &str,
	) -> Result<crate::ports::capabilities::execution_pod::BackgroundProcesses> {
		Err(refused("a stored tree runs no commands"))
	}
	async fn stop_background(
		&self,
		_outside: &mut crate::OutsideTx,
		_operation_id: &str,
	) -> Result<crate::ports::capabilities::execution_pod::CommandResult> {
		Err(refused("a stored tree runs no commands"))
	}
	async fn python_start(
		&self,
		_outside: &mut crate::OutsideTx,
		_request: &crate::ports::capabilities::execution_pod::PythonStartRequest,
	) -> Result<crate::ports::capabilities::execution_pod::PythonSession> {
		Err(refused("a stored tree runs no commands"))
	}
	async fn stop_run(
		&self,
		_outside: &mut crate::OutsideTx,
		_scratch_space_id: &str,
		_run_id: &str,
		_reason: crate::ports::capabilities::execution_pod::RunStopReason,
	) -> Result<Vec<String>> {
		Err(refused("a stored tree runs no commands"))
	}
	async fn background_log(
		&self,
		_outside: &mut crate::OutsideTx,
		_request: &crate::ports::capabilities::execution_pod::LogRequest,
	) -> Result<crate::ports::capabilities::execution_pod::LogChunk> {
		Err(refused("a stored tree runs no commands"))
	}
	async fn file_read(
		&self,
		_outside: &mut crate::OutsideTx,
		request: &FileReadRequest,
	) -> Result<FileChunk> {
		StoredTree::file_read(self, request).await
	}
	async fn file_search(
		&self,
		_outside: &mut crate::OutsideTx,
		request: &FileSearchRequest,
	) -> Result<FileSearchResult> {
		StoredTree::file_search(self, request).await
	}
	async fn file_patch(
		&self,
		_outside: &mut crate::OutsideTx,
		_request: &crate::ports::capabilities::execution_pod::FilePatchRequest,
	) -> Result<crate::ports::capabilities::execution_pod::FilePatchResult> {
		Err(refused("a stored tree is read-only"))
	}
	async fn file_write(
		&self,
		_outside: &mut crate::OutsideTx,
		_request: &crate::ports::capabilities::execution_pod::FileWriteRequest,
	) -> Result<crate::ports::capabilities::execution_pod::FileWriteResult> {
		Err(refused("a stored tree is read-only"))
	}
	async fn file_manifest(
		&self,
		_outside: &mut crate::OutsideTx,
		request: &FileManifestRequest,
	) -> Result<FileManifestResult> {
		StoredTree::file_manifest(self, request).await
	}
	async fn preview_start(
		&self,
		_outside: &mut crate::OutsideTx,
		_request: &crate::ports::capabilities::execution_pod::PreviewStartRequest,
	) -> Result<crate::ports::capabilities::execution_pod::PreviewTarget> {
		Err(refused("a stored tree runs no commands"))
	}
	async fn preview_stop(
		&self,
		_outside: &mut crate::OutsideTx,
		_operation_id: &str,
	) -> Result<()> {
		Err(refused("a stored tree runs no commands"))
	}
	async fn mcp_start(
		&self,
		_outside: &mut crate::OutsideTx,
		_request: &crate::ports::capabilities::execution_pod::McpStartRequest,
	) -> Result<crate::ports::capabilities::execution_pod::McpSession> {
		Err(refused("a stored tree runs no commands"))
	}
	async fn mcp_call(
		&self,
		_outside: &mut crate::OutsideTx,
		_request: &crate::ports::capabilities::execution_pod::McpCallRequest,
	) -> Result<crate::ports::capabilities::execution_pod::McpCallResult> {
		Err(refused("a stored tree runs no commands"))
	}
	async fn mcp_stop(&self, _outside: &mut crate::OutsideTx, _operation_id: &str) -> Result<()> {
		Err(refused("a stored tree runs no commands"))
	}
	async fn python_cell(
		&self,
		_outside: &mut crate::OutsideTx,
		_request: &crate::ports::capabilities::execution_pod::CommandRequest,
	) -> Result<crate::ports::capabilities::execution_pod::CommandResult> {
		Err(refused("a stored tree runs no commands"))
	}
	async fn python_stop(
		&self,
		_outside: &mut crate::OutsideTx,
		_scratch_space_id: &str,
		_run_id: &str,
	) -> Result<()> {
		Err(refused("a stored tree runs no commands"))
	}
	async fn change_log(
		&self,
		_outside: &mut crate::OutsideTx,
		_scratch_space_id: &str,
		_offset: u64,
		_limit: u32,
	) -> Result<crate::ports::capabilities::execution_pod::ChangeLogChunk> {
		Err(refused("a stored tree has no change log"))
	}
	async fn viewer_heartbeat(
		&self,
		_outside: &mut crate::OutsideTx,
		_scratch_space_id: &str,
		_viewer_id: &str,
	) -> Result<()> {
		Err(refused("a stored tree has no viewers"))
	}
	async fn stop(&self, _outside: &mut crate::OutsideTx, _scratch_space_id: &str) -> Result<()> {
		Err(refused("a stored tree has no Pod"))
	}
	async fn delete(&self, _outside: &mut crate::OutsideTx, _scratch_space_id: &str) -> Result<()> {
		Err(refused("a stored tree is read-only"))
	}
}

#[cfg(test)]
mod tests;
