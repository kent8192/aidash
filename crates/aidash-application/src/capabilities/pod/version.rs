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
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, BufReader};

type Result<T> = std::result::Result<T, ExecutionPodError>;

const MAX_LINE: u64 = (1 << 20) + 1;
const SNIPPET_CHARS: usize = 2000;

fn manifest_order(path: &str) -> (Vec<&str>, &str) {
	let mut parts: Vec<_> = path.split('/').collect();
	let name = parts.pop().unwrap_or_default();
	(parts, name)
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

fn glob(pattern: &str) -> Result<globset::GlobMatcher> {
	super::files::glob_matcher(pattern).map_err(|_| refused("invalid glob"))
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

	async fn ignored(
		&self,
		path: &str,
		names: &[String],
		cache: &mut BTreeMap<String, ignore::gitignore::Gitignore>,
	) -> Result<bool> {
		if names.is_empty() {
			return Ok(false);
		}
		let parts: Vec<_> = path.split('/').collect();
		for end in 1..=parts.len() {
			let mut ignored = false;
			for depth in 0..end {
				let dir = parts[..depth].join("/");
				if !cache.contains_key(&dir) {
					let mut builder = ignore::gitignore::GitignoreBuilder::new("");
					for name in names {
						let rule_path = if dir.is_empty() {
							name.clone()
						} else {
							format!("{dir}/{name}")
						};
						if let Some(file) = self.files.get(&rule_path) {
							if file.size > 1 << 20 {
								return Err(refused("ignore file exceeds limit"));
							}
							let bytes = self.bytes(file, 0, file.size).await?;
							if let Ok(text) = std::str::from_utf8(&bytes) {
								for line in text.lines() {
									builder
										.add_line(None, line)
										.map_err(|_| refused("invalid ignore rule"))?;
								}
							}
						}
					}
					cache.insert(
						dir.clone(),
						builder
							.build()
							.map_err(|_| refused("invalid ignore rules"))?,
					);
				}
				let matched = cache[&dir].matched(parts[depth..end].join("/"), end < parts.len());
				if !matched.is_none() {
					ignored = matched.is_ignore();
				}
			}
			if ignored {
				return Ok(true);
			}
		}
		Ok(false)
	}

	pub async fn file_manifest(&self, request: &FileManifestRequest) -> Result<FileManifestResult> {
		let include: Vec<globset::GlobMatcher> = request
			.include
			.iter()
			.map(|g| glob(g))
			.collect::<Result<_>>()?;
		let exclude: Vec<globset::GlobMatcher> = request
			.exclude
			.iter()
			.map(|g| glob(g))
			.collect::<Result<_>>()?;
		let limit = request.max_files.map_or(usize::MAX, |n| n as usize);
		let mut files = Vec::new();
		let mut truncated = false;
		let mut rules = BTreeMap::new();
		let mut entries: Vec<_> = self.files.iter().collect();
		entries.sort_by_cached_key(|(path, _)| manifest_order(path));
		let after = request.after.as_deref().map(manifest_order);
		for (path, file) in entries {
			if !under(path, &request.root)
				|| after
					.as_ref()
					.is_some_and(|cursor| &manifest_order(path) <= cursor)
			{
				continue;
			}
			let included = include.iter().any(|g| g.is_match(path));
			if !included
				&& (exclude.iter().any(|g| g.is_match(path))
					|| self
						.ignored(path, &request.ignore_files, &mut rules)
						.await?)
			{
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
			Some(
				fancy_regex::RegexBuilder::new(&request.pattern)
					.backtrack_limit(100_000)
					.delegate_size_limit(1 << 20)
					.build()
					.map_err(|_| refused("invalid regular expression"))?,
			)
		} else {
			None
		};
		let glob = request.glob.as_deref().map(glob).transpose()?;
		let started = Instant::now();
		let mut matches = Vec::new();
		let mut truncated = false;
		let mut scanned = false;
		let mut entries: Vec<_> = self.files.iter().collect();
		entries.sort_by(|(a, _), (b, _)| a.split('/').cmp(b.split('/')));
		for (path, file) in entries {
			if request
				.after
				.as_ref()
				.is_some_and(|after| path.split('/').lt(after.path.split('/')))
				|| request
					.path
					.as_deref()
					.is_some_and(|root| !under(path, root))
				|| glob.as_ref().is_some_and(|g| !g.is_match(path))
			{
				continue;
			}
			let skip = request
				.after
				.as_ref()
				.filter(|a| a.path == *path)
				.map_or(0, |a| a.line);
			let mut reader = BufReader::new(
				self.blobs
					.get(&self.tenant, file.digest, None)
					.await
					.map_err(transport)?
					.ok_or_else(|| refused("the stored file is no longer available"))?,
			);
			let mut raw = Vec::new();
			let mut number = 0;
			let mut skipping = false;
			let mut batch = Vec::new();
			let mut next = None;
			// Keep hits provisional until the entire file passes text validation.
			loop {
				raw.clear();
				let n = (&mut reader)
					.take(MAX_LINE)
					.read_until(b'\n', &mut raw)
					.await
					.map_err(|e| {
						transport(crate::Error::upstream(
							crate::upstream::Service::BlobStore,
							"search stored file",
							e,
						))
					})?;
				if n == 0 {
					break;
				}
				if !skipping {
					number += 1;
				}
				if raw.contains(&0) {
					batch.clear();
					next = None;
					break;
				}
				let continues = n as u64 == MAX_LINE && !raw.ends_with(b"\n");
				if skipping || continues {
					skipping = continues;
					truncated = true;
					continue;
				}
				let Ok(line) = std::str::from_utf8(&raw) else {
					batch.clear();
					next = None;
					break;
				};
				if number <= skip || next.is_some() {
					continue;
				}
				if scanned
					&& (number == skip + 1 || number % 64 == 0)
					&& started.elapsed().as_secs() >= request.seconds.max(1)
				{
					next = Some(SearchPosition {
						path: path.clone(),
						line: number - 1,
					});
					continue;
				}
				scanned = true;
				let line = line.trim_end_matches(['\r', '\n']);
				let found = match &pattern {
					Some(re) => re
						.is_match(line)
						.map_err(|_| refused("regular expression exceeded its search limit"))?,
					None => line.contains(&request.pattern),
				};
				if !found {
					continue;
				}
				if matches.len() + batch.len() == request.max_results as usize {
					next = Some(SearchPosition {
						path: path.clone(),
						line: number - 1,
					});
					continue;
				}
				let text: String = line.chars().take(SNIPPET_CHARS).collect();
				batch.push(FileMatch {
					path: path.clone(),
					line: number,
					truncated: text.len() < line.len(),
					text,
				});
			}
			matches.extend(batch);
			if next.is_some() {
				return Ok(FileSearchResult {
					matches,
					truncated: true,
					next,
				});
			}
		}
		Ok(FileSearchResult {
			matches,
			truncated,
			next: None,
		})
	}
}

#[async_trait::async_trait]
impl crate::ports::capabilities::execution_pod::ExecutionPodRuntime for StoredTree {
	async fn ensure(
		&self,
		_settings: &crate::ports::capabilities::execution_pod::ExecutionPodSettings,
	) -> Result<crate::ports::capabilities::execution_pod::PodReceipt> {
		Err(refused("a stored tree has no Pod"))
	}
	async fn execute(
		&self,
		_request: &crate::ports::capabilities::execution_pod::CommandRequest,
	) -> Result<crate::ports::capabilities::execution_pod::CommandResult> {
		Err(refused("a stored tree runs no commands"))
	}
	async fn result(
		&self,
		_operation_id: &str,
	) -> Result<crate::ports::capabilities::execution_pod::CommandResult> {
		Err(refused("a stored tree runs no commands"))
	}
	async fn cancel_waiting(&self, _scratch_space_id: &str, _run_id: &str) -> Result<()> {
		Err(refused("a stored tree runs no commands"))
	}
	async fn backgrounds(
		&self,
		_scratch_space_id: &str,
	) -> Result<crate::ports::capabilities::execution_pod::BackgroundProcesses> {
		Err(refused("a stored tree runs no commands"))
	}
	async fn stop_background(
		&self,
		_operation_id: &str,
	) -> Result<crate::ports::capabilities::execution_pod::CommandResult> {
		Err(refused("a stored tree runs no commands"))
	}
	async fn python_start(
		&self,
		_request: &crate::ports::capabilities::execution_pod::PythonStartRequest,
	) -> Result<crate::ports::capabilities::execution_pod::PythonSession> {
		Err(refused("a stored tree runs no commands"))
	}
	async fn stop_run(
		&self,
		_scratch_space_id: &str,
		_run_id: &str,
		_reason: crate::ports::capabilities::execution_pod::RunStopReason,
	) -> Result<Vec<String>> {
		Err(refused("a stored tree runs no commands"))
	}
	async fn background_log(
		&self,
		_request: &crate::ports::capabilities::execution_pod::LogRequest,
	) -> Result<crate::ports::capabilities::execution_pod::LogChunk> {
		Err(refused("a stored tree runs no commands"))
	}
	async fn file_read(&self, request: &FileReadRequest) -> Result<FileChunk> {
		StoredTree::file_read(self, request).await
	}
	async fn file_search(&self, request: &FileSearchRequest) -> Result<FileSearchResult> {
		StoredTree::file_search(self, request).await
	}
	async fn file_patch(
		&self,
		_request: &crate::ports::capabilities::execution_pod::FilePatchRequest,
	) -> Result<crate::ports::capabilities::execution_pod::FilePatchResult> {
		Err(refused("a stored tree is read-only"))
	}
	async fn file_write(
		&self,
		_request: &crate::ports::capabilities::execution_pod::FileWriteRequest,
	) -> Result<crate::ports::capabilities::execution_pod::FileWriteResult> {
		Err(refused("a stored tree is read-only"))
	}
	async fn file_manifest(&self, request: &FileManifestRequest) -> Result<FileManifestResult> {
		StoredTree::file_manifest(self, request).await
	}
	async fn preview_start(
		&self,
		_request: &crate::ports::capabilities::execution_pod::PreviewStartRequest,
	) -> Result<crate::ports::capabilities::execution_pod::PreviewTarget> {
		Err(refused("a stored tree runs no commands"))
	}
	async fn preview_stop(&self, _operation_id: &str) -> Result<()> {
		Err(refused("a stored tree runs no commands"))
	}
	async fn mcp_start(
		&self,
		_request: &crate::ports::capabilities::execution_pod::McpStartRequest,
	) -> Result<crate::ports::capabilities::execution_pod::McpSession> {
		Err(refused("a stored tree runs no commands"))
	}
	async fn mcp_call(
		&self,
		_request: &crate::ports::capabilities::execution_pod::McpCallRequest,
	) -> Result<crate::ports::capabilities::execution_pod::McpCallResult> {
		Err(refused("a stored tree runs no commands"))
	}
	async fn mcp_stop(&self, _operation_id: &str) -> Result<()> {
		Err(refused("a stored tree runs no commands"))
	}
	async fn python_cell(
		&self,
		_request: &crate::ports::capabilities::execution_pod::CommandRequest,
	) -> Result<crate::ports::capabilities::execution_pod::CommandResult> {
		Err(refused("a stored tree runs no commands"))
	}
	async fn python_stop(&self, _scratch_space_id: &str, _run_id: &str) -> Result<()> {
		Err(refused("a stored tree runs no commands"))
	}
	async fn change_log(
		&self,
		_scratch_space_id: &str,
		_offset: u64,
		_limit: u32,
	) -> Result<crate::ports::capabilities::execution_pod::ChangeLogChunk> {
		Err(refused("a stored tree has no change log"))
	}
	async fn viewer_heartbeat(&self, _scratch_space_id: &str, _viewer_id: &str) -> Result<()> {
		Err(refused("a stored tree has no viewers"))
	}
	async fn stop(&self, _scratch_space_id: &str) -> Result<()> {
		Err(refused("a stored tree has no Pod"))
	}
	async fn delete(&self, _scratch_space_id: &str) -> Result<()> {
		Err(refused("a stored tree is read-only"))
	}
}

#[cfg(test)]
mod tests;
