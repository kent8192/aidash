//! A stored tree of a Scratch Space read like a Pod (#1384 decisions 2 and 3):
//! the Space Base, or the checkpoint of a Task Layer whose Pod is not running.
//! It answers the Runner's three read routes from the manifest and the Tenant's
//! blobs, so `file_read` and `file_search` keep their results and limits. Every
//! other route is refused: nothing runs and nothing is written here.
use crate::ports::{
	blob_store::BlobStore,
	capabilities::execution_pod::{
		ExecutionPodError, ExecutionPodErrorCode, FileChunk, FileManifestRequest,
		FileManifestResult, FileMatch, FileReadRequest, FileSearchRequest, FileSearchResult,
		ManifestFile, SearchPosition,
	},
};
use aidash_domain::capabilities::Digest;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use std::{collections::BTreeMap, sync::Arc, time::Instant};
use tokio::io::AsyncReadExt as _;

type Result<T> = std::result::Result<T, ExecutionPodError>;

/// A line search reads at most this much of one file; a larger file is skipped,
/// as the Runner skips files it cannot read as text.
const SEARCH_FILE_BYTES: u64 = 4 << 20;
/// A matched line is cut to this many bytes and marked truncated.
const SNIPPET_BYTES: usize = 500;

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
	files: BTreeMap<String, StoredFile>,
}

fn refused(message: &str) -> ExecutionPodError {
	ExecutionPodError::Remote {
		code: ExecutionPodErrorCode::InvalidRequest,
		message: message.into(),
		call: None,
	}
}

fn transport(error: crate::Error) -> ExecutionPodError {
	ExecutionPodError::Transport(error)
}

// The root exists even in a saved tree with no files.
fn is_tree_root(root: &str) -> bool {
	matches!(root.trim_matches('/'), "" | ".")
}

/// Whether `path` lies under `root` (`.` or empty is the whole tree).
fn under(path: &str, root: &str) -> bool {
	let root = root.trim_matches('/');
	is_tree_root(root) || path == root || path.starts_with(&format!("{root}/"))
}

fn glob(pattern: &str) -> Result<regex::Regex> {
	let mut expression = String::from("^");
	for character in pattern.chars() {
		match character {
			'*' => expression.push_str(".*"),
			'?' => expression.push('.'),
			other => expression.push_str(&regex::escape(&other.to_string())),
		}
	}
	expression.push('$');
	regex::RegexBuilder::new(&expression)
		.size_limit(1 << 20)
		.build()
		.map_err(|_| refused("invalid glob"))
}

impl StoredTree {
	pub fn new(
		blobs: Arc<dyn BlobStore>,
		tenant: impl Into<String>,
		files: BTreeMap<String, StoredFile>,
	) -> Self {
		Self {
			blobs,
			tenant: tenant.into(),
			files,
		}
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
		let file = self
			.files
			.get(&request.path)
			.ok_or_else(|| refused(&format!("Scratch Space file unavailable: {}", request.path)))?;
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

	pub fn file_manifest(&self, request: &FileManifestRequest) -> Result<FileManifestResult> {
		let include: Vec<regex::Regex> = request
			.include
			.iter()
			.map(|g| glob(g))
			.collect::<Result<_>>()?;
		let exclude: Vec<regex::Regex> = request
			.exclude
			.iter()
			.map(|g| glob(g))
			.collect::<Result<_>>()?;
		let limit = request.max_files.map_or(usize::MAX, |n| n as usize);
		let mut files = Vec::new();
		let mut truncated = false;
		for (path, file) in &self.files {
			if !under(path, &request.root)
				|| request
					.after
					.as_deref()
					.is_some_and(|after| path.as_str() <= after)
			{
				continue;
			}
			let included = include.iter().any(|g| g.is_match(path));
			if !included && exclude.iter().any(|g| g.is_match(path)) {
				continue;
			}
			if files.len() == limit {
				truncated = true;
				break;
			}
			files.push(ManifestFile {
				path: path.clone(),
				size: file.size,
				sha256: file.digest.to_string(),
			});
		}
		if files.is_empty()
			&& !request.missing_ok
			&& !is_tree_root(&request.root)
			&& !self.files.keys().any(|p| under(p, &request.root))
		{
			return Err(refused(&format!(
				"Scratch Space file unavailable: {}",
				request.root
			)));
		}
		Ok(FileManifestResult {
			files,
			skipped_symlinks: Vec::new(),
			truncated,
		})
	}

	pub async fn file_search(&self, request: &FileSearchRequest) -> Result<FileSearchResult> {
		let pattern = if request.regex {
			regex::RegexBuilder::new(&request.pattern)
				.size_limit(1 << 20)
				.build()
				.map_err(|_| refused("invalid regular expression"))?
		} else {
			regex::RegexBuilder::new(&regex::escape(&request.pattern))
				.build()
				.map_err(|_| refused("invalid pattern"))?
		};
		let glob = request.glob.as_deref().map(glob).transpose()?;
		let started = Instant::now();
		let mut matches = Vec::new();
		let max = request.max_results as usize;
		for (path, file) in &self.files {
			if let Some(after) = &request.after
				&& path.as_str() < after.path.as_str()
			{
				continue;
			}
			if !request.path.as_deref().is_none_or(|root| under(path, root))
				|| !glob.as_ref().is_none_or(|g| g.is_match(path))
				|| file.size > SEARCH_FILE_BYTES
			{
				continue;
			}
			if started.elapsed().as_secs() >= request.seconds.max(1) {
				return Ok(FileSearchResult {
					matches,
					truncated: true,
					next: Some(SearchPosition {
						path: path.clone(),
						line: 0,
					}),
				});
			}
			let bytes = self.bytes(file, 0, file.size).await?;
			let Ok(text) = std::str::from_utf8(&bytes) else {
				continue;
			};
			let skip = match &request.after {
				Some(after) if after.path == *path => after.line,
				_ => 0,
			};
			for (index, line) in text.lines().enumerate() {
				let number = index as u64 + 1;
				if number <= skip || !pattern.is_match(line) {
					continue;
				}
				if matches.len() == max {
					return Ok(FileSearchResult {
						matches,
						truncated: true,
						next: Some(SearchPosition {
							path: path.clone(),
							line: number - 1,
						}),
					});
				}
				let mut end = line.len().min(SNIPPET_BYTES);
				while !line.is_char_boundary(end) {
					end -= 1;
				}
				matches.push(FileMatch {
					path: path.clone(),
					line: number,
					text: line[..end].to_owned(),
					truncated: end < line.len(),
				});
			}
		}
		Ok(FileSearchResult {
			matches,
			truncated: false,
			next: None,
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
		StoredTree::file_manifest(self, request)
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
