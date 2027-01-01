//! gVisor ExecutionPod command, Python, and enabled Plugin stdio MCP adapters for a leased Run.
use super::{binding::plugin_package, scratch};
use crate::Store;
use aidash_application::{
	Error, OutsideTx, Result,
	plugin_stdio::StdioSessions,
	ports::{
		WorkspaceRepository,
		tools::{PluginServer, SessionScope, StdioPluginHost, StdioPluginSessions},
	},
	worker_budget::{SpoolFile, WorkerSpool},
};
use aidash_domain::{
	ForbiddenReason, RunAuthority, RunKind, agent_code,
	agent_plugin::{McpServer, PluginFile, schema_digest},
	agent_result::{AgentResult, Explain, Explanation, Quote, QuoteAuthor, SameCall},
	ids::{ExecutionGeneration, PluginId},
	provider::ToolSpec,
	statement,
};
use aidash_integrations::runner::{PluginAccess, PluginAction, PodLease, RunnerRefusal, StdioHost};
use aidash_runner_protocol::{
	CommandCode, CommandRequest, CommandResult, EgressCredential, ExecutionPodErrorCode,
	FileManifestRequest, FileReadRequest, FileWriteRequest,
};
use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use std::{
	collections::{BTreeMap, HashMap},
	fs,
	io::{self, Read as _, Seek as _, Write as _},
	num::NonZeroU64,
	path::Path,
	sync::{Arc, Mutex, OnceLock},
	time::{Duration, Instant},
};
use uuid::Uuid;

const CHUNK_BYTES: usize = 1024 * 1024;
const MAX_SYNC_FILE_BYTES: u64 = 64 * 1024 * 1024;
/// How much of a sync from the Pod stays in memory before it goes to the disk.
const SAVE_AT_BYTES: usize = if cfg!(test) { 1024 } else { 128 * 1024 * 1024 };
const POLL_INTERVAL: Duration = Duration::from_millis(300);
/// How long the file requests of one sync share a look at the Run, which reads its whole Workspace.
/// The Runner is asked for no more than 30 seconds on one lease either.
const LEASE_SHARED_FOR: Duration = Duration::from_secs(5);
/// How long the files of an ended command are asked for when the Runner cannot say whether their
/// Pod is gone or only out of reach.
const POD_LOSS_GRACE: Duration = Duration::from_secs(30);
const POD_LOSS_INTERVAL: Duration = Duration::from_secs(1);
/// Where the context of a Run keeps the command that was last sent to the Runner.
const POD_COMMAND: &str = "pod_command";

fn denied() -> Error {
	Error::ForbiddenBecause(ForbiddenReason::WrongScope)
}

/// Size and SHA-256 by path.
type Inventory = BTreeMap<String, (u64, String)>;
type LocalFiles = Vec<(String, Vec<u8>, String)>;

/// Fails with the first file over the limit: to leave it out would say that it is not here.
fn walk_local_dir(
	root: &Path,
	current: &Path,
	out: &mut LocalFiles,
) -> std::result::Result<(), SyncError> {
	let entries = match fs::read_dir(current) {
		Ok(entries) => entries,
		Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
		Err(err) => return Err(Error::Port(Box::new(err)).into()),
	};
	for entry in entries {
		let entry = entry.map_err(|err| Error::Port(Box::new(err)))?;
		let file_type = entry
			.file_type()
			.map_err(|err| Error::Port(Box::new(err)))?;
		if file_type.is_symlink() {
			continue;
		}
		let name = entry.file_name();
		let Some(name_str) = name.to_str() else {
			continue;
		};
		if name_str.eq_ignore_ascii_case(".aidash") || name_str.starts_with(".writing-") {
			continue;
		}
		let path = entry.path();
		if file_type.is_dir() {
			walk_local_dir(root, &path, out)?;
		} else if file_type.is_file() {
			let rel = path
				.strip_prefix(root)
				.map_err(|_| Error::Invalid("Invalid scratch path".into()))?
				.components()
				.map(|c| c.as_os_str().to_str().unwrap_or_default())
				.collect::<Vec<_>>()
				.join("/");
			if rel.is_empty() {
				continue;
			}
			let size = entry
				.metadata()
				.map_err(|err| Error::Port(Box::new(err)))?
				.len();
			if size > MAX_SYNC_FILE_BYTES {
				return Err(SyncError::TooLarge { path: rel, size });
			}
			let bytes = fs::read(&path).map_err(|err| Error::Port(Box::new(err)))?;
			let digest = format!("{:x}", Sha256::digest(&bytes));
			out.push((rel, bytes, digest));
		}
	}
	Ok(())
}

fn collect_local_files(root: &Path) -> std::result::Result<LocalFiles, SyncError> {
	let mut out = Vec::new();
	walk_local_dir(root, root, &mut out)?;
	out.sort_by(|a, b| a.0.cmp(&b.0));
	Ok(out)
}

/// Which Pod incarnation a command was sent to. It is saved before the command goes out, so
/// without it the command never did, unless [`PodExecution::started_in`] is missing too. A Run
/// makes one call at a time.
#[derive(Serialize, Deserialize)]
struct PodCommand {
	id: Uuid,
	pod_generation: NonZeroU64,
}

/// What a command in the Pod needs of its Run.
#[async_trait]
trait PodHost: Send + Sync {
	fn spool(&self) -> &Arc<WorkerSpool>;
	fn authority(&self) -> RunAuthority;
	/// A lease of the Pod incarnation `pod_generation`, as long as the Run holds its own authority.
	async fn lease(&self, outside: &mut OutsideTx, pod_generation: NonZeroU64) -> Result<PodLease>;
	/// Attach to (or create/rebind) the Run's Execution Pod and return its active `pod_generation`.
	async fn ensure(
		&self,
		outside: &mut OutsideTx,
		runner: &crate::registry::Runner,
	) -> Result<NonZeroU64>;
	async fn egress(&self, outside: &mut OutsideTx) -> Result<Option<EgressCredential>>;
	/// The Pod incarnation `operation` was sent to.
	async fn sent_to(&self, outside: &mut OutsideTx, operation: Uuid)
	-> Result<Option<NonZeroU64>>;
	/// Remember that `operation` goes to the Pod incarnation `pod_generation`.
	async fn sending(
		&self,
		outside: &mut OutsideTx,
		operation: Uuid,
		pod_generation: NonZeroU64,
	) -> Result<()>;
	async fn files(&self, outside: &mut OutsideTx) -> std::result::Result<LocalFiles, SyncError>;
	async fn remove(&self, outside: &mut OutsideTx, paths: Vec<String>) -> Result<()>;
	async fn save(&self, outside: &mut OutsideTx, files: Vec<(String, Vec<u8>)>) -> Result<()>;
}

struct RunHost<'a> {
	store: &'a Store,
	auth: RunAuthority,
	judge: bool,
}

#[async_trait]
impl PodHost for RunHost<'_> {
	fn spool(&self) -> &Arc<WorkerSpool> {
		self.store.admission.spool()
	}
	fn authority(&self) -> RunAuthority {
		self.auth
	}

	async fn lease(&self, outside: &mut OutsideTx, pod_generation: NonZeroU64) -> Result<PodLease> {
		let Self { auth, judge, .. } = *self;
		self.store
			.read_workspace(outside, auth.workspace_id, move |state, now| {
				let run = state.admit(auth, now)?;
				if (run.role_kind == RunKind::GoalJudge) != judge {
					return Err(denied());
				}
				let expires_at = run
					.lease_expires_at
					.filter(|end| *end > now)
					.unwrap_or_else(|| now + chrono::Duration::minutes(1));
				Ok(crate::registry::pod_lease_for(
					SessionScope::Run(auth),
					pod_generation,
					expires_at,
				))
			})
			.await
	}

	async fn ensure(
		&self,
		outside: &mut OutsideTx,
		runner: &crate::registry::Runner,
	) -> Result<NonZeroU64> {
		let lease = self.lease(outside, NonZeroU64::MIN).await?;
		let (ensured, _) = runner.ensure_pod(self.store, outside, &lease, 4).await?;
		Ok(ensured.pod_generation)
	}

	async fn egress(&self, outside: &mut OutsideTx) -> Result<Option<EgressCredential>> {
		// A Goal judge checks what the others made and has no network.
		if self.judge {
			return Ok(None);
		}
		crate::egress::pod_credential(self.store, outside, self.auth).await
	}

	async fn sent_to(
		&self,
		outside: &mut OutsideTx,
		operation: Uuid,
	) -> Result<Option<NonZeroU64>> {
		let auth = self.auth;
		self.store
			.read_workspace(outside, auth.workspace_id, move |state, now| {
				state.admit(auth, now)?;
				let kept: Option<PodCommand> =
					state.task(auth.task_id)?.kept(auth.run_id, POD_COMMAND)?;
				Ok(kept
					.filter(|command| command.id == operation)
					.map(|command| command.pod_generation))
			})
			.await
	}

	async fn sending(
		&self,
		outside: &mut OutsideTx,
		operation: Uuid,
		pod_generation: NonZeroU64,
	) -> Result<()> {
		let auth = self.auth;
		let command = PodCommand {
			id: operation,
			pod_generation,
		};
		self.store
			.transact(outside, auth.workspace_id, move |state, now| {
				state.admit(auth, now)?;
				state
					.task_mut(auth.task_id)?
					.keep(auth.run_id, POD_COMMAND, &command)
			})
			.await
	}

	async fn files(&self, outside: &mut OutsideTx) -> std::result::Result<LocalFiles, SyncError> {
		let root = scratch::volume(self.store, outside, self.auth).await?;
		outside
			.exclusive(async || {
				tokio::task::spawn_blocking(move || collect_local_files(&root))
					.await
					.map_err(|err| Error::Port(Box::new(err)))?
			})
			.await
	}

	async fn remove(&self, outside: &mut OutsideTx, paths: Vec<String>) -> Result<()> {
		scratch::remove(self.store, outside, self.auth, paths).await
	}

	async fn save(&self, outside: &mut OutsideTx, files: Vec<(String, Vec<u8>)>) -> Result<()> {
		scratch::save_all(self.store, outside, self.auth, files).await
	}
}

/// The lease of the requests of one sync.
struct SyncLease {
	pod_generation: NonZeroU64,
	last: Option<(Instant, PodLease)>,
}

impl SyncLease {
	fn new(pod_generation: NonZeroU64) -> Self {
		Self {
			pod_generation,
			last: None,
		}
	}

	async fn current(&mut self, host: &dyn PodHost, outside: &mut OutsideTx) -> Result<PodLease> {
		if let Some((asked, lease)) = self.last
			&& asked.elapsed() < LEASE_SHARED_FOR
		{
			return Ok(lease);
		}
		let asked = Instant::now();
		let lease = host.lease(outside, self.pod_generation).await?;
		self.last = Some((asked, lease));
		Ok(lease)
	}
}

/// Every file in the Pod's Scratch Space. The Runner answers in pages, and only the whole list can
/// tell that a file is gone.
async fn remote_files(
	host: &dyn PodHost,
	outside: &mut OutsideTx,
	runner: &crate::registry::Runner,
	leases: &mut SyncLease,
) -> Result<Inventory> {
	let mut files = Inventory::new();
	let mut after = None;
	loop {
		let lease = leases.current(host, outside).await?;
		let page = runner
			.http
			.pod(&lease)
			.file_manifest(
				outside,
				&FileManifestRequest {
					scratch_space_id: host.authority().run_id.to_string(),
					root: ".".into(),
					ignore_files: vec![],
					exclude: vec![".aidash/**".into()],
					include: vec![],
					max_files: None,
					after: after.clone(),
					missing_ok: true,
				},
			)
			.await?;
		let last = page.files.last().map(|file| file.path.clone());
		for file in page.files {
			let path = file.path.trim_start_matches("./").to_owned();
			files.insert(path, (file.size, file.sha256));
		}
		if !page.truncated {
			return Ok(files);
		}
		if last.is_none() || last == after {
			return Err(Error::Conflict("Incomplete file list of the Pod".into()));
		}
		after = last;
	}
}

/// Whether the Runner lists `path`, so that a file missing from its list is gone.
fn is_listed(path: &str) -> bool {
	let mut parts = path.split('/');
	!path.is_empty()
		&& !parts
			.clone()
			.next()
			.is_some_and(|part| part.eq_ignore_ascii_case(".aidash"))
		&& !parts.any(|part| part == ".git")
}

/// What the Scratch Space here has.
async fn inventory(
	host: &dyn PodHost,
	outside: &mut OutsideTx,
) -> std::result::Result<Inventory, SyncError> {
	let files = host.files(outside).await?;
	Ok(files
		.into_iter()
		.map(|(path, bytes, sha256)| (path, (bytes.len() as u64, sha256)))
		.collect())
}

/// Bring the files here into the Pod. Returns what is the same on both sides then. A file that only
/// the Pod has is not among it, because it still has to come here.
async fn sync_to_pod(
	host: &dyn PodHost,
	outside: &mut OutsideTx,
	runner: &crate::registry::Runner,
	pod_generation: NonZeroU64,
) -> std::result::Result<Inventory, SyncError> {
	let auth = host.authority();
	let local = host.files(outside).await?;
	let run = auth.run_id.to_string();
	let mut leases = SyncLease::new(pod_generation);
	let remote = remote_files(host, outside, runner, &mut leases).await?;
	let mut known = Inventory::new();
	for (path, bytes, sha256) in local {
		let size = bytes.len() as u64;
		if remote.get(&path) == Some(&(size, sha256.clone())) {
			known.insert(path, (size, sha256));
			continue;
		}
		let mut offset = 0usize;
		loop {
			let end = (offset + CHUNK_BYTES).min(bytes.len());
			let final_chunk = end == bytes.len();
			let lease = leases.current(host, outside).await?;
			let written = runner
				.http
				.pod(&lease)
				.file_write(
					outside,
					&FileWriteRequest {
						scratch_space_id: run.clone(),
						run_id: run.clone(),
						path: path.clone(),
						data: STANDARD.encode(&bytes[offset..end]),
						offset: offset as u64,
						final_chunk,
						mode: Some(0o644),
					},
				)
				.await?;
			if written.size != end as u64 {
				return Err(Error::Conflict("Incomplete Scratch sync to Pod".into()).into());
			}
			if final_chunk {
				break;
			}
			offset = end;
		}
		known.insert(path, (size, sha256));
	}
	Ok(known)
}

/// Why the files did not come from here to a Pod, or from there.
#[derive(Debug, thiserror::Error)]
enum SyncError {
	#[error(
		"{path} has {size} bytes. A file in the Scratch Space can have up to {MAX_SYNC_FILE_BYTES} \
		 bytes (64 MiB)."
	)]
	TooLarge { path: String, size: u64 },
	#[error(transparent)]
	Other(#[from] Error),
}

/// Files from the Pod that wait on the disk until all of them are here.
struct Spooled {
	file: fs::File,
	// Release the bytes only after closing the file, including on cancellation.
	_quota: Option<SpoolFile>,
	/// The path and size of each, in order.
	files: Vec<(String, usize)>,
}

impl Spooled {
	fn write(files: Vec<(String, Vec<u8>)>, quota: Option<SpoolFile>) -> io::Result<Self> {
		let mut file = match &quota {
			Some(file) => {
				use std::os::unix::fs::OpenOptionsExt;
				fs::OpenOptions::new()
					.read(true)
					.write(true)
					.create_new(true)
					.mode(0o600)
					.open(file.path())?
			}
			None => scratch::spool()?,
		};
		let mut sizes = Vec::with_capacity(files.len());
		for (path, bytes) in files {
			file.write_all(&bytes)?;
			sizes.push((path, bytes.len()));
		}
		Ok(Self {
			file,
			files: sizes,
			_quota: quota,
		})
	}

	fn read(mut self) -> io::Result<Vec<(String, Vec<u8>)>> {
		self.file.rewind()?;
		self.files
			.into_iter()
			.map(|(path, size)| {
				let mut bytes = vec![0; size];
				self.file.read_exact(&mut bytes)?;
				Ok((path, bytes))
			})
			.collect()
	}
}

async fn on_disk<T: Send + 'static>(
	outside: &mut OutsideTx,
	work: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> Result<T> {
	outside
		.exclusive(async || {
			tokio::task::spawn_blocking(work)
				.await
				.map_err(|err| Error::Port(Box::new(err)))?
				.map_err(|err| Error::Port(Box::new(err)))
		})
		.await
}

/// Bring the files of the Pod of `pod_generation` here. Nothing changes here before all of them
/// have come, because the Pod can be lost at any time. If one is too large, nothing changes at all.
async fn sync_from_pod(
	host: &dyn PodHost,
	outside: &mut OutsideTx,
	runner: &crate::registry::Runner,
	pod_generation: NonZeroU64,
	known: &Inventory,
) -> std::result::Result<(), SyncError> {
	let run = host.authority().run_id.to_string();
	let mut leases = SyncLease::new(pod_generation);
	let mut remote = remote_files(host, outside, runner, &mut leases).await?;
	remote.retain(|path, _| is_listed(path));
	if let Some((path, (size, _))) = remote
		.iter()
		.find(|(_, (size, _))| *size > MAX_SYNC_FILE_BYTES)
	{
		return Err(SyncError::TooLarge {
			path: path.clone(),
			size: *size,
		});
	}
	let stale = known
		.keys()
		.filter(|path| is_listed(path) && !remote.contains_key(*path))
		.cloned()
		.collect();
	let mut spooled = Vec::new();
	let mut fetched = Vec::new();
	let mut held = 0;
	for (path, (size, sha256)) in remote {
		if known.get(&path) == Some(&(size, sha256)) {
			continue;
		}
		let mut bytes = Vec::with_capacity(size as usize);
		let mut offset = 0u64;
		loop {
			let lease = leases.current(host, outside).await?;
			let chunk = runner
				.http
				.pod(&lease)
				.file_read(
					outside,
					&FileReadRequest {
						scratch_space_id: run.clone(),
						path: path.clone(),
						offset: Some(offset),
						limit: CHUNK_BYTES as u32,
					},
				)
				.await?;
			let decoded = STANDARD
				.decode(&chunk.data)
				.map_err(|_| Error::Conflict("Invalid base64 chunk from Pod".into()))?;
			bytes.extend_from_slice(&decoded);
			if chunk.eof || chunk.next_offset >= chunk.size || decoded.is_empty() {
				break;
			}
			offset = chunk.next_offset;
		}
		held += bytes.len();
		fetched.push((path, bytes));
		if held >= SAVE_AT_BYTES {
			let files = std::mem::take(&mut fetched);
			// Earlier batches still hold their bytes. Waiting for them would deadlock.
			let spool = host.spool();
			let quota = if spool.directory().is_some() {
				Some(
					spool
						.try_create(
							&host.authority().workspace_id.to_string(),
							held as u64,
							"pod_sync",
						)
						.map_err(Error::from)?,
				)
			} else {
				None
			};
			spooled.push(on_disk(outside, move || Spooled::write(files, quota)).await?);
			held = 0;
		}
	}
	// Before anything is saved, because a directory may have taken the place of a file.
	host.remove(outside, stale).await?;
	host.save(outside, fetched).await?;
	for files in spooled {
		let files = on_disk(outside, move || files.read()).await?;
		host.save(outside, files).await?;
	}
	Ok(())
}

fn decode_stream(encoded: Option<&str>) -> String {
	let Some(raw) = encoded.filter(|s| !s.is_empty()) else {
		return String::new();
	};
	match STANDARD.decode(raw) {
		Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
		Err(_) => raw.to_owned(),
	}
}

fn ended_the_pod(result: &CommandResult) -> bool {
	result.error_code.as_deref() == Some("memory_limit_exceeded")
}

fn refused_with(error: &Error) -> Option<&ExecutionPodErrorCode> {
	RunnerRefusal::of(error).map(|refusal| &refusal.code)
}

/// Whether the Runner is sure that the command never started. Once nothing can start in its Pod any
/// more either, it can be sent again.
fn never_started(error: &Error) -> bool {
	refused_with(error) == Some(&ExecutionPodErrorCode::CommandNotFound)
}

/// The refusal of a command that the Runner will not take as the Agent wrote it. It has no record of
/// it then, and no Pod would take it either.
fn refused_as_invalid(error: &Error) -> Option<&RunnerRefusal> {
	use ExecutionPodErrorCode as Code;
	RunnerRefusal::of(error)
		.filter(|refusal| matches!(refusal.code, Code::InvalidRequest | Code::RequestTooLarge))
}

/// Whether the Runner has lost track of the command, which may have run.
fn is_untraceable(error: &Error) -> bool {
	refused_with(error) == Some(&ExecutionPodErrorCode::CommandConflict)
}

/// Whether the Pod itself is gone, and with it the files in it.
fn is_pod_gone(error: &Error) -> bool {
	use ExecutionPodErrorCode as Code;
	matches!(
		refused_with(error),
		Some(
			Code::StaleGeneration
				| Code::PodDiscarded
				| Code::PodInterrupted
				| Code::PodIdentityMissing
				| Code::NodeLost
				| Code::AdmissionUnverified
		)
	)
}

/// Whether the Runner cannot reach the Pod, which may be gone.
fn is_pod_out_of_reach(error: &Error) -> bool {
	use ExecutionPodErrorCode as Code;
	matches!(
		refused_with(error),
		Some(Code::RunnerUnavailable | Code::PodUnavailable)
	)
}

/// What an Agent is told about a command that did not end with its result and its files here.
enum Unsettled {
	/// A file that is here already. The command did not run.
	TooLargeToSend {
		words: String,
	},
	/// The Runner did not take the command, which did not run.
	Invalid {
		words: String,
	},
	OutcomeUnknown,
	FilesLost {
		result: Value,
	},
	FileTooLarge {
		words: String,
		result: Value,
	},
	FilesRefused {
		words: String,
		result: Value,
	},
}

impl Explain for Unsettled {
	fn explain(&self) -> Explanation {
		// The output of the command and the names of its files can hold anybody's words.
		let unrecorded = |words: String| Quote::new(QuoteAuthor::Unrecorded, words);
		match self {
			Self::TooLargeToSend { words } => Explanation::new(
				agent_code!("scratch_file_too_large"),
				statement!(
					"The command did not run, because a file in the Scratch Space is too large to be there for it. No file was changed. Make the file smaller or delete it with the file tools, and then call this again."
				),
				SameCall::FailsAgain,
			)
			.quoting(unrecorded(words.clone())),
			Self::Invalid { words } => Explanation::new(
				agent_code!("command_invalid"),
				statement!(
					"The command did not run, because the Runner refused the call as invalid. Its words are quoted here. Give cwd as a path relative to the Scratch Space, without a leading slash and without a .. part. Keep the command short, without NUL characters: put long code in a file and run that."
				),
				SameCall::FailsAgain,
			)
			.quoting(unrecorded(words.clone())),
			Self::OutcomeUnknown => Explanation::new(
				agent_code!("command_outcome_unknown"),
				statement!(
					"The Worker that sent this command was replaced, and the record of the command is lost. The command may have run in part or in full. It was not run again, and changes it made to files may be missing."
				),
				SameCall::Unknown,
			),
			Self::FilesLost { result } => Explanation::new(
				agent_code!("command_files_lost"),
				statement!(
					"The command ran, and its result is quoted here. The Pod that it ran in is gone, so changes it made to files may be missing. It was not run again."
				),
				SameCall::Unknown,
			)
			.quoting(unrecorded(result.to_string())),
			Self::FileTooLarge { words, result } => Explanation::new(
				agent_code!("scratch_file_too_large"),
				statement!(
					"The command ran, and its result is quoted here. It left a file that is too large to keep, so none of its changes to files were saved. The files are as they were before the command."
				),
				SameCall::Unknown,
			)
			.quoting(unrecorded(words.clone()))
			.quoting(unrecorded(result.to_string())),
			Self::FilesRefused { words, result } => Explanation::new(
				agent_code!("command_files_refused"),
				statement!(
					"The command ran, and its result is quoted here. Its changes to files could not all be saved, for the reason that is quoted too."
				),
				SameCall::Unknown,
			)
			.quoting(unrecorded(words.clone()))
			.quoting(unrecorded(result.to_string())),
		}
	}
}

fn format_command_result(result: &CommandResult) -> Value {
	json!({
		"status": result.status,
		"exit_code": result.exit_code,
		"stdout": decode_stream(result.stdout.as_deref()),
		"stderr": decode_stream(result.stderr.as_deref()),
		"truncated": result.truncated.unwrap_or(false),
		"error_code": result.error_code,
		"message": result.message,
	})
}

pub(super) struct PodExecution {
	pub auth: RunAuthority,
	pub judge: bool,
	pub operation_id: Uuid,
	pub code: String,
	pub cwd: Option<String>,
	pub timeout_seconds: Option<u32>,
	pub recovering: bool,
	/// See [`aidash_harness::Invocation::started_in`].
	pub started_in: Option<ExecutionGeneration>,
}

pub(super) async fn execute_command(
	store: &Store,
	outside: &mut OutsideTx,
	call: PodExecution,
) -> Result<AgentResult> {
	let runner = crate::registry::Runner::configured()
		.await?
		.ok_or_else(|| Error::Unavailable("Runner disabled".into()))?;
	let host = RunHost {
		store,
		auth: call.auth,
		judge: call.judge,
	};
	run_command(&host, outside, &runner, call).await
}

/// Run a command once, whichever Workers come and go meanwhile.
///
/// The Run attaches to its Execution Pod first (`host.ensure`), which suspends and rebinds a live
/// Pod from an earlier execution generation (terminating its processes and settling in-flight
/// commands as `interrupted`) or starts a fresh incarnation if the old one was discarded/released.
/// When recovering a command, we then check the journal of the incarnation it was sent to:
/// completed -> sync files (if same incarnation) and return; interrupted -> `OutcomeUnknown`;
/// `command_not_found` -> run it once now.
async fn run_command(
	host: &dyn PodHost,
	outside: &mut OutsideTx,
	runner: &crate::registry::Runner,
	call: PodExecution,
) -> Result<AgentResult> {
	let operation = call.operation_id;
	let is_untracked = call.recovering && call.started_in.is_none();
	let sent_to = if call.recovering {
		host.sent_to(outside, operation).await?
	} else {
		None
	};
	let pod_generation = host.ensure(outside, runner).await?;
	if let Some(sent_gen) = sent_to {
		match result_of(host, outside, runner, sent_gen, operation).await {
			Ok(result) if sent_gen == pod_generation => {
				return settle_same_pod(host, outside, runner, pod_generation, result).await;
			}
			Ok(result) => {
				if result.status == "interrupted"
					|| matches!(
						result.status.as_str(),
						"running" | "waiting" | "queued" | "starting" | "stopping"
					) {
					return Ok(AgentResult::uncertain(&Unsettled::OutcomeUnknown));
				}
				return Ok(without_files(&result));
			}
			Err(error) if never_started(&error) => {}
			Err(error)
				if is_untraceable(&error) || (sent_gen < pod_generation && is_pod_gone(&error)) =>
			{
				return Ok(AgentResult::uncertain(&Unsettled::OutcomeUnknown));
			}
			Err(error) => return Err(error),
		}
	}
	if is_untracked {
		return Ok(AgentResult::uncertain(&Unsettled::OutcomeUnknown));
	}
	let run = host.authority().run_id.to_string();
	let request = CommandRequest {
		operation_id: operation.to_string(),
		scratch_space_id: run.clone(),
		run_id: run,
		code: CommandCode::Script(call.code),
		expected_session_id: None,
		cwd: call.cwd,
		duty_thread_id: None,
		timeout_seconds: Some(call.timeout_seconds.unwrap_or(120).clamp(1, 300)),
		background: false,
		notify_on_exit: false,
		proxy_credential: host.egress(outside).await?,
	};
	let known = match sync_to_pod(host, outside, runner, pod_generation).await {
		Ok(known) => known,
		Err(error @ SyncError::TooLarge { .. }) => {
			let words = error.to_string();
			return Ok(AgentResult::rejected(&Unsettled::TooLargeToSend { words }));
		}
		Err(SyncError::Other(error)) => return Err(error),
	};
	host.sending(outside, operation, pod_generation).await?;
	let lease = host.lease(outside, pod_generation).await?;
	let started = match runner.http.pod(&lease).execute(outside, &request).await {
		Ok(started) => started,
		Err(error) => {
			// As an error of the call, every next Worker would send it again.
			let Some(refusal) = refused_as_invalid(&error) else {
				return Err(error);
			};
			let words = refusal.message.clone();
			return Ok(AgentResult::rejected(&Unsettled::Invalid { words }));
		}
	};
	let result = until_ended(host, outside, runner, pod_generation, started).await?;
	if result.status == "interrupted" {
		return Ok(AgentResult::uncertain(&Unsettled::OutcomeUnknown));
	}
	// The memory limit ended the whole Pod, so there is nothing to copy. The Agent must still learn why.
	if ended_the_pod(&result) {
		return Ok(with_files(&result));
	}
	match sync_from_pod(host, outside, runner, pod_generation, &known).await {
		Ok(()) => Ok(with_files(&result)),
		Err(error) => not_saved(error, &result),
	}
}

async fn result_of(
	host: &dyn PodHost,
	outside: &mut OutsideTx,
	runner: &crate::registry::Runner,
	pod_generation: NonZeroU64,
	operation: Uuid,
) -> Result<CommandResult> {
	let lease = host.lease(outside, pod_generation).await?;
	runner
		.http
		.pod(&lease)
		.result(outside, &operation.to_string())
		.await
}

async fn until_ended(
	host: &dyn PodHost,
	outside: &mut OutsideTx,
	runner: &crate::registry::Runner,
	pod_generation: NonZeroU64,
	mut result: CommandResult,
) -> Result<CommandResult> {
	while matches!(
		result.status.as_str(),
		"running" | "waiting" | "queued" | "starting" | "stopping"
	) {
		tokio::time::sleep(POLL_INTERVAL).await;
		let lease = host.lease(outside, pod_generation).await?;
		result = runner
			.http
			.pod(&lease)
			.result(outside, &result.operation_id)
			.await?;
	}
	Ok(result)
}

fn with_files(result: &CommandResult) -> AgentResult {
	AgentResult::Done {
		data: format_command_result(result),
	}
}

fn without_files(result: &CommandResult) -> AgentResult {
	if ended_the_pod(result) {
		return with_files(result);
	}
	AgentResult::uncertain(&Unsettled::FilesLost {
		result: format_command_result(result),
	})
}

/// What the Agent learns if the files cannot come here. As an error of the call, these would read as
/// if the command had not run. Any other error stays one, and the next attempt asks again.
fn not_saved(error: SyncError, result: &CommandResult) -> Result<AgentResult> {
	use aidash_domain::Error as Rule;
	let words = error.to_string();
	let result = format_command_result(result);
	let why = match error {
		SyncError::TooLarge { .. } => Unsettled::FileTooLarge { words, result },
		SyncError::Other(
			Error::Conflict(_)
			| Error::Invalid(_)
			| Error::Domain(Rule::Conflict(_) | Rule::Invalid(_)),
		) => Unsettled::FilesRefused { words, result },
		SyncError::Other(error) => return Err(error),
	};
	Ok(AgentResult::failed(&why, true))
}

/// Finish a command that ran in the active Pod incarnation `pod_generation`.
async fn settle_same_pod(
	host: &dyn PodHost,
	outside: &mut OutsideTx,
	runner: &crate::registry::Runner,
	pod_generation: NonZeroU64,
	result: CommandResult,
) -> Result<AgentResult> {
	let result = until_ended(host, outside, runner, pod_generation, result).await?;
	if result.status == "interrupted" {
		return Ok(AgentResult::uncertain(&Unsettled::OutcomeUnknown));
	}
	if ended_the_pod(&result) {
		return Ok(with_files(&result));
	}
	// The command got every file from here before it started, so one that the Pod has no more was
	// deleted by it.
	let known = match inventory(host, outside).await {
		Ok(known) => known,
		Err(error) => return not_saved(error, &result),
	};
	let since = Instant::now();
	loop {
		match sync_from_pod(host, outside, runner, pod_generation, &known).await {
			Ok(()) => return Ok(with_files(&result)),
			Err(SyncError::Other(error)) if is_pod_gone(&error) => break,
			Err(SyncError::Other(error)) if is_pod_out_of_reach(&error) => {
				if since.elapsed() >= POD_LOSS_GRACE {
					break;
				}
				tokio::time::sleep(POD_LOSS_INTERVAL).await;
			}
			Err(error) => return not_saved(error, &result),
		}
	}
	Ok(without_files(&result))
}

pub(super) async fn execute_python(
	store: &Store,
	outside: &mut OutsideTx,
	mut call: PodExecution,
) -> Result<AgentResult> {
	let encoded = STANDARD.encode(call.code.as_bytes());
	call.code = format!(
		"python3 -c \"import base64; exec(compile(base64.b64decode('{encoded}'), '<code_interpreter>', 'exec'), {{'__name__': '__main__'}}) \""
	);
	execute_command(store, outside, call).await
}

type SessionKey = (Uuid, Uuid, Uuid, i64, PluginId);

fn stdio_pool() -> &'static Mutex<HashMap<SessionKey, Arc<StdioSessions>>> {
	static POOL: OnceLock<Mutex<HashMap<SessionKey, Arc<StdioSessions>>>> = OnceLock::new();
	POOL.get_or_init(Mutex::default)
}

/// Evict the exact generation even when the slot future is cancelled.
pub(super) struct PluginLease(pub RunAuthority);
impl PluginLease {
	fn take_sessions(&self) -> Vec<Arc<StdioSessions>> {
		let auth = self.0;
		stdio_pool()
			.lock()
			.unwrap_or_else(|e| e.into_inner())
			.extract_if(|&(ws, task, run, generation, _), _| {
				(ws, task, run, generation)
					== (
						auth.workspace_id.get(),
						auth.task_id.get(),
						auth.run_id.get(),
						auth.generation.get(),
					)
			})
			.map(|(_, session)| session)
			.collect()
	}
	pub(super) async fn close(self, outside: &mut OutsideTx) {
		for session in self.take_sessions() {
			if let Err(error) = session.close(outside).await {
				tracing::debug!(%error,"Run Plugin session was already unavailable");
			}
		}
	}
}
impl Drop for PluginLease {
	fn drop(&mut self) {
		drop(self.take_sessions());
	}
}

struct RunPluginAccess {
	store: Store,
	auth: RunAuthority,
	plugin_id: PluginId,
	runner: crate::registry::Runner,
	ensured: tokio::sync::Mutex<Option<(Uuid, std::num::NonZeroU64)>>,
}

fn pod_ensure_target(
	ensured: Option<(Uuid, std::num::NonZeroU64)>,
	lease: &PodLease,
	action: &PluginAction<'_>,
) -> Option<(Uuid, std::num::NonZeroU64)> {
	if matches!(action, PluginAction::Stop(_)) {
		return None;
	}
	let target = (lease.pod_id, lease.pod_generation);
	(ensured != Some(target)).then_some(target)
}

#[async_trait]
impl PluginAccess for RunPluginAccess {
	async fn admit(
		&self,
		outside: &mut OutsideTx,
		scope: SessionScope,
		server: &PluginServer,
		action: PluginAction<'_>,
	) -> Result<(PodLease, Option<EgressCredential>)> {
		if scope != SessionScope::Run(self.auth) {
			return Err(denied());
		}
		if matches!(action, PluginAction::Stop(_)) {
			let cached_gen = self.ensured.lock().await.map(|(_, pod_gen)| pod_gen);
			let pod_gen = match cached_gen {
				Some(pod_gen) => pod_gen,
				None => self
					.store
					.get_execution_pod(outside, self.auth.workspace_id, self.auth.run_id)
					.await?
					.map_or(NonZeroU64::MIN, |pod| pod.pod_generation),
			};
			let lease = crate::registry::pod_lease_for(
				scope,
				pod_gen,
				chrono::Utc::now() + chrono::Duration::minutes(1),
			);
			return Ok((lease, None));
		}
		let id_str = self.plugin_id.to_string();
		let auth = self.auth;
		let expires_at = self
			.store
			.read_workspace(outside, auth.workspace_id, move |state, now| {
				let run = state.participant(auth, now)?;
				if !state.definition(run)?.agent.uses.plugins.contains(&id_str) {
					return Err(denied());
				}
				Ok(run
					.lease_expires_at
					.filter(|end| *end > now)
					.unwrap_or_else(|| now + chrono::Duration::minutes(1)))
			})
			.await?;
		let (loaded, _) = plugin_package(&self.store, outside, auth, self.plugin_id).await?;
		if loaded.manifest.name != server.plugin
			|| loaded.digest != server.digest
			|| !loaded.servers.contains_key(&server.server)
		{
			return Err(denied());
		}
		let current_gen = self
			.store
			.get_execution_pod(outside, auth.workspace_id, auth.run_id)
			.await?
			.map_or(NonZeroU64::MIN, |pod| pod.pod_generation);
		let mut lease = crate::registry::pod_lease_for(scope, current_gen, expires_at);
		let mut ensured = self.ensured.lock().await;
		if pod_ensure_target(*ensured, &lease, &action).is_some() {
			let (actual, _) = self
				.runner
				.ensure_pod(&self.store, outside, &lease, 4)
				.await?;
			*ensured = Some((actual.pod_id, actual.pod_generation));
			lease = actual;
		}
		Ok((lease, None))
	}
}

fn sanitize_ident(raw: &str) -> String {
	raw.chars()
		.map(|c| {
			if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
				c
			} else {
				'_'
			}
		})
		.collect()
}

pub(super) fn mcp_tool_name(server: &str, tool: &str) -> String {
	let candidate = format!("mcp__{}__{}", sanitize_ident(server), sanitize_ident(tool));
	if candidate.len() <= 64 {
		candidate
	} else {
		let hash = format!("{:x}", Sha256::digest(candidate.as_bytes()));
		format!("{}_{}", &candidate[..55], &hash[..8])
	}
}

async fn sessions_for(
	store: &Store,
	auth: RunAuthority,
	plugin_id: PluginId,
	files: Vec<PluginFile>,
) -> Result<Option<Arc<StdioSessions>>> {
	let Some(runner) = crate::registry::Runner::configured().await? else {
		return Ok(None);
	};
	let key = (
		auth.workspace_id.get(),
		auth.task_id.get(),
		auth.run_id.get(),
		auth.generation.get(),
		plugin_id,
	);
	if let Some(existing) = stdio_pool()
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.get(&key)
		.cloned()
	{
		return Ok(Some(existing));
	}
	let scope = SessionScope::Run(auth);
	let host: Arc<dyn StdioPluginHost> = Arc::new(StdioHost::new(
		scope,
		files,
		runner.http.clone(),
		Arc::new(RunPluginAccess {
			store: store.clone(),
			auth,
			plugin_id,
			runner,
			ensured: tokio::sync::Mutex::new(None),
		}),
	)?);
	let created = Arc::new(StdioSessions::bind(scope, host));
	let mut guard = stdio_pool().lock().unwrap_or_else(|e| e.into_inner());
	Ok(Some(guard.entry(key).or_insert_with(|| created).clone()))
}

pub(super) async fn list_plugin_mcp_tools(
	store: &Store,
	outside: &mut OutsideTx,
	auth: RunAuthority,
	plugin_id: PluginId,
) -> Result<Vec<ToolSpec>> {
	let (loaded, files) = plugin_package(store, outside, auth, plugin_id).await?;
	let has_stdio = loaded
		.servers
		.values()
		.any(|s| matches!(s, McpServer::Stdio(_)));
	if !has_stdio {
		return Ok(Vec::new());
	}
	let Some(sessions) = sessions_for(store, auth, plugin_id, files).await? else {
		return Ok(Vec::new());
	};
	let mut specs = Vec::new();
	for (server_name, server_cfg) in &loaded.servers {
		let McpServer::Stdio(stdio_cfg) = server_cfg else {
			continue;
		};
		let server_ref = PluginServer {
			plugin: loaded.manifest.name.clone(),
			digest: loaded.digest.clone(),
			server: server_name.clone(),
		};
		let listed = StdioPluginSessions::list(
			sessions.as_ref(),
			outside,
			auth.run_id.get(),
			&server_ref,
			stdio_cfg,
		)
		.await?;
		for tool in listed {
			specs.push(ToolSpec {
				name: mcp_tool_name(server_name.as_str(), &tool.name),
				description: tool.description.unwrap_or_else(|| {
					format!("Plugin {} MCP tool {}", loaded.manifest.name, tool.name)
				}),
				parameters: tool.input_schema,
			});
		}
	}
	Ok(specs)
}

pub(super) async fn call_plugin_mcp_tool(
	store: &Store,
	outside: &mut OutsideTx,
	auth: RunAuthority,
	invocation_id: Uuid,
	bound_name: &str,
	arguments: Value,
) -> Result<Option<AgentResult>> {
	let plugin_ids = store
		.read_workspace(outside, auth.workspace_id, move |state, now| {
			let current = state.participant(auth, now)?;
			Ok(state.definition(current)?.agent.uses.plugins)
		})
		.await?;
	for raw_id in plugin_ids {
		let plugin_id: PluginId = raw_id.parse().map_err(|_| denied())?;
		let (loaded, files) = match plugin_package(store, outside, auth, plugin_id).await {
			Ok(package) => package,
			// An Administrator turned it off, or removed it.
			Err(Error::NotFound(_)) => continue,
			Err(error) => return Err(error),
		};
		if !loaded
			.servers
			.values()
			.any(|s| matches!(s, McpServer::Stdio(_)))
		{
			continue;
		}
		let Some(sessions) = sessions_for(store, auth, plugin_id, files).await? else {
			continue;
		};
		for (server_name, server_cfg) in &loaded.servers {
			let McpServer::Stdio(stdio_cfg) = server_cfg else {
				continue;
			};
			let server_ref = PluginServer {
				plugin: loaded.manifest.name.clone(),
				digest: loaded.digest.clone(),
				server: server_name.clone(),
			};
			let listed = StdioPluginSessions::list(
				sessions.as_ref(),
				outside,
				auth.run_id.get(),
				&server_ref,
				stdio_cfg,
			)
			.await?;
			if let Some(target) = listed
				.iter()
				.find(|t| mcp_tool_name(server_name.as_str(), &t.name) == bound_name)
			{
				let digest = schema_digest(&target.input_schema);
				let answer = StdioPluginSessions::call(
					sessions.as_ref(),
					outside,
					auth.run_id.get(),
					&server_ref,
					stdio_cfg,
					&target.name,
					&digest,
					false,
					arguments,
					&invocation_id.to_string(),
				)
				.await?;
				return Ok(Some(AgentResult::from_transport(answer)));
			}
		}
	}
	Ok(None)
}

#[cfg(test)]
mod tests {
	use super::*;
	use aidash_domain::ids::{ExecutionGeneration, RunId, TaskId, WorkspaceId};
	use chrono::Utc;
	use std::{collections::VecDeque, num::NonZeroU64};

	mod command_tests;

	fn sample_lease(execution_generation: i64, pod_generation: u64) -> PodLease {
		let auth = RunAuthority {
			workspace_id: WorkspaceId::from(Uuid::from_u128(1)),
			task_id: TaskId::from(Uuid::from_u128(2)),
			run_id: RunId::from(Uuid::from_u128(3)),
			generation: ExecutionGeneration::try_from(execution_generation).unwrap(),
		};
		crate::registry::pod_lease_for(
			SessionScope::Run(auth),
			NonZeroU64::new(pod_generation).unwrap(),
			Utc::now(),
		)
	}

	#[test]
	fn pod_ensure_runs_before_plugin_file_upload_and_re_ensures_only_on_new_generation() {
		let gen1 = sample_lease(1, 1);
		let expected_gen1 = (gen1.pod_id, NonZeroU64::new(1).unwrap());
		assert_eq!(
			pod_ensure_target(None, &gen1, &PluginAction::Check),
			Some(expected_gen1)
		);
		assert_eq!(
			pod_ensure_target(Some(expected_gen1), &gen1, &PluginAction::Check),
			None
		);
		assert_eq!(
			pod_ensure_target(
				Some(expected_gen1),
				&gen1,
				&PluginAction::Start(Uuid::from_u128(9))
			),
			None
		);
		assert_eq!(
			pod_ensure_target(None, &gen1, &PluginAction::Stop(Uuid::from_u128(9))),
			None
		);

		let gen2 = sample_lease(2, 2);
		let expected_gen2 = (gen2.pod_id, NonZeroU64::new(2).unwrap());
		assert_eq!(
			pod_ensure_target(Some(expected_gen1), &gen2, &PluginAction::Check),
			Some(expected_gen2)
		);
	}

	/// Regression: a timeout of the lookup ran the command a second time.
	#[test]
	fn a_recovered_command_starts_again_only_if_the_runner_never_had_it() {
		let refusal = |code: &str, status| {
			Error::Port(Box::new(RunnerRefusal {
				route: "/v2/commands/result".into(),
				status,
				code: code.into(),
				message: String::new(),
				detail: None,
				trace_id: None,
			}))
		};
		assert!(never_started(&refusal("command_not_found", 409)));
		for error in [
			refusal("command_conflict", 409),
			refusal("runner_unavailable", 503),
			refusal("stale_generation", 409),
			Error::Port(Box::new(aidash_integrations::runner::RunnerTimeout {
				route: "/v2/commands/result".into(),
				seconds: 60,
			})),
			Error::Unavailable("connection reset".into()),
		] {
			assert!(!never_started(&error), "{error}");
		}
	}

	/// The status of a command, or why there is none.
	type Answer = std::result::Result<&'static str, &'static str>;

	/// The Runner, and the Scratch Space of the one Pod incarnation that lives. It lists two files
	/// at a time.
	#[derive(Default)]
	struct Pod {
		files: Mutex<BTreeMap<String, Vec<u8>>>,
		/// Files with a size that no test wants to hold.
		huge: Mutex<BTreeMap<String, u64>>,
		/// The file whose reading ends the Pod.
		lost_at: Mutex<Option<String>>,
		/// Active `pod_generation` incarnation. Rebinding the same `pod_generation` preserves files.
		live: Mutex<u64>,
		/// What each `pod_generation` knows of its commands. None once it is lost.
		journal: Mutex<Option<BTreeMap<(u64, String), Value>>>,
		/// What the next questions for a result get, whatever the journal has: a status or a refusal.
		next_answers: Mutex<VecDeque<Answer>>,
		/// What happened, in order.
		log: Mutex<Vec<String>>,
	}

	impl Pod {
		const PAGE: usize = 2;

		/// One whose journal is there from the start.
		fn recording() -> Arc<Self> {
			let pod = Self::default();
			*pod.journal.lock().unwrap() = Some(BTreeMap::new());
			Arc::new(pod)
		}

		fn note(&self, what: String) {
			self.log.lock().unwrap().push(what);
		}

		fn log(&self) -> Vec<String> {
			std::mem::take(&mut *self.log.lock().unwrap())
		}

		fn commands(
			&self,
			action: &str,
			at: u64,
			ask: &Value,
		) -> std::result::Result<Value, &'static str> {
			let mut live = self.live.lock().unwrap();
			if action == "pods/ensure" {
				self.note(format!("ensure {at}"));
				if at < *live {
					return Err("stale_generation");
				}
				let reused = *live == at;
				if at > *live {
					self.files.lock().unwrap().clear();
					*live = at;
				} else if let Some(journal) = self.journal.lock().unwrap().as_mut() {
					// Rebinding suspends first, settling any active commands as `interrupted`.
					for ((pod_gen, _), entry) in journal.iter_mut() {
						if *pod_gen == at
							&& matches!(
								entry["status"].as_str(),
								Some("running" | "waiting" | "queued" | "starting" | "stopping")
							) {
							entry["status"] = json!("interrupted");
						}
					}
				}
				return Ok(json!({
					"protocol": "aidash-runner/3",
					"pod": "pod",
					"claim": "claim",
					"pod_uid": format!("uid-{at}"),
					"node": "node-1",
					"reused": reused,
				}));
			}
			let id = ask["operation_id"].as_str().unwrap().to_owned();
			let mut journal = self.journal.lock().unwrap();
			if action == "commands/result" {
				self.note(format!("ask {at}"));
				if let Some(answer) = self.next_answers.lock().unwrap().pop_front() {
					return answer.map(|status| json!({"operation_id": id, "status": status}));
				}
				let journal = journal.as_ref().ok_or("command_conflict")?;
				return journal.get(&(at, id)).cloned().ok_or("command_not_found");
			}
			if ask["cwd"]
				.as_str()
				.is_some_and(|path| path.starts_with('/'))
			{
				self.note(format!("refuse {at}"));
				return Err("invalid_request");
			}
			self.note(format!("run {at}"));
			if at != *live {
				return Err("stale_generation");
			}
			let mut files = self.files.lock().unwrap();
			files.remove("old.txt");
			files.insert("made.txt".into(), format!("made on {at}").into_bytes());
			let result = json!({
				"operation_id": id,
				"status": "completed",
				"exit_code": 0,
				"stdout": STANDARD.encode(format!("ran on {at}")),
			});
			let journal = journal.get_or_insert_default();
			journal.insert((at, id), result.clone());
			Ok(result)
		}

		fn answer(
			&self,
			action: &str,
			at: u64,
			ask: &Value,
		) -> std::result::Result<Value, &'static str> {
			let Some(action) = action.strip_prefix("files/") else {
				return self.commands(action, at, ask);
			};
			let live = *self.live.lock().unwrap();
			if live != 0 && live != at {
				return Err("stale_generation");
			}
			let mut files = self.files.lock().unwrap();
			Ok(match action {
				"manifest" => {
					let huge = self.huge.lock().unwrap();
					let after = ask["after"].as_str().unwrap_or_default();
					let mut left = files.iter().filter(|(path, _)| path.as_str() > after);
					let page: Vec<_> = left
						.by_ref()
						.take(Self::PAGE)
						.map(|(path, bytes)| {
							let sha256 = format!("{:x}", Sha256::digest(bytes));
							let size = huge.get(path).copied().unwrap_or(bytes.len() as u64);
							json!({"path": path, "size": size, "sha256": sha256})
						})
						.collect();
					json!({"files": page, "skipped_symlinks": [], "truncated": left.next().is_some()})
				}
				"write" => {
					let bytes = STANDARD.decode(ask["data"].as_str().unwrap()).unwrap();
					let size = bytes.len();
					assert_eq!((&ask["offset"], &ask["final"]), (&json!(0), &json!(true)));
					files.insert(ask["path"].as_str().unwrap().into(), bytes);
					json!({"size": size})
				}
				"read" => {
					let path = ask["path"].as_str().unwrap();
					if self.lost_at.lock().unwrap().as_deref() == Some(path) {
						files.clear();
						*self.live.lock().unwrap() = at + 1;
						return Err("stale_generation");
					}
					let bytes = &files[path];
					let size = bytes.len();
					json!({"data": STANDARD.encode(bytes), "size": size, "next_offset": size, "eof": true})
				}
				other => panic!("unexpected {other}"),
			})
		}
	}

	/// A Runner in front of `pod`, for as long as the other two are kept.
	async fn runner_of(
		pod: &Arc<Pod>,
	) -> (
		crate::registry::Runner,
		aidash_integrations::runner::fixture::Fixture,
		reinhardt_test::msw::MockServiceWorker,
	) {
		use aidash_integrations::runner::{RunnerHttp, fixture::Fixture};
		use reinhardt_test::msw::{MockResponse, MockServiceWorker, rest};

		let upstream = MockServiceWorker::new();
		for action in [
			"files/manifest",
			"files/read",
			"files/write",
			"pods/ensure",
			"commands/submit",
			"commands/result",
		] {
			let pod = pod.clone();
			let route = regex::Regex::new(&format!("/{action}$")).unwrap();
			upstream.handle(rest::post(route).respond_with(move |request| {
				let ask: Value = request.body_json().unwrap();
				let at = ask["placement"]["pod_generation"].as_u64().unwrap();
				match pod.answer(action, at, &ask) {
					Ok(answer) => MockResponse::json(answer),
					Err(code) => {
						let status = if code == "invalid_request" { 400 } else { 409 };
						MockResponse::json(json!({"code": code, "message": code}))
							.with_status(status)
					}
				}
			}));
		}
		upstream.start().await;
		let front = Fixture::new(&upstream.url()).await;
		let runner = crate::registry::Runner::at(RunnerHttp {
			endpoint: front.endpoint.clone(),
			tls: front.tls(),
		});
		(runner, front, upstream)
	}

	/// A Run without a database, whose Scratch Space and Pod incarnation outlive its Workers.
	struct Worker {
		spool: Arc<WorkerSpool>,
		generation: i64,
		pod_generation: Arc<Mutex<NonZeroU64>>,
		pod: Arc<Pod>,
		files: Arc<Mutex<BTreeMap<String, Vec<u8>>>>,
		sent: Arc<Mutex<Option<(Uuid, NonZeroU64)>>>,
		started_in: Option<ExecutionGeneration>,
	}

	impl Worker {
		fn first(pod: &Arc<Pod>) -> Self {
			let files = [("kept.txt", "kept"), ("old.txt", "old")]
				.map(|(path, text)| (path.to_owned(), text.as_bytes().to_vec()));
			Self {
				spool: WorkerSpool::disabled(),
				generation: 1,
				pod_generation: Arc::new(Mutex::new(NonZeroU64::MIN)),
				pod: pod.clone(),
				files: Arc::new(Mutex::new(files.into())),
				sent: Arc::default(),
				started_in: Some(ExecutionGeneration::try_from(1).unwrap()),
			}
		}

		/// The Worker that takes the Run over on the same Pod incarnation.
		fn next(&self) -> Self {
			Self {
				spool: self.spool.clone(),
				generation: self.generation + 1,
				pod_generation: self.pod_generation.clone(),
				pod: self.pod.clone(),
				files: self.files.clone(),
				sent: self.sent.clone(),
				started_in: self.started_in,
			}
		}

		/// Simulate the Execution Pod being replaced (incarnation advances).
		fn replace_pod(&self) -> NonZeroU64 {
			let mut guard = self.pod_generation.lock().unwrap();
			let next = guard.checked_add(1).unwrap();
			*guard = next;
			next
		}

		fn texts(&self) -> Vec<(String, String)> {
			let files = self.files.lock().unwrap();
			files
				.iter()
				.map(|(path, bytes)| (path.clone(), String::from_utf8(bytes.clone()).unwrap()))
				.collect()
		}
	}

	#[async_trait]
	impl PodHost for Worker {
		fn spool(&self) -> &Arc<WorkerSpool> {
			&self.spool
		}
		fn authority(&self) -> RunAuthority {
			let SessionScope::Run(auth) = sample_lease(self.generation, 1).scope else {
				unreachable!()
			};
			auth
		}

		async fn lease(&self, _: &mut OutsideTx, pod_generation: NonZeroU64) -> Result<PodLease> {
			let end = Utc::now() + chrono::Duration::minutes(1);
			Ok(crate::registry::pod_lease_for(
				SessionScope::Run(self.authority()),
				pod_generation,
				end,
			))
		}

		async fn ensure(
			&self,
			outside: &mut OutsideTx,
			runner: &crate::registry::Runner,
		) -> Result<NonZeroU64> {
			let pod_gen = *self.pod_generation.lock().unwrap();
			let lease = self.lease(outside, pod_gen).await?;
			let pod = runner.http.pod(&lease);
			pod.ensure(outside, &runner.image, 4, None, "test-tenant")
				.await?;
			Ok(pod_gen)
		}

		async fn egress(&self, _: &mut OutsideTx) -> Result<Option<EgressCredential>> {
			Ok(None)
		}

		async fn sent_to(&self, _: &mut OutsideTx, operation: Uuid) -> Result<Option<NonZeroU64>> {
			let sent = *self.sent.lock().unwrap();
			Ok(sent.filter(|(id, _)| *id == operation).map(|(_, at)| at))
		}

		async fn sending(
			&self,
			_: &mut OutsideTx,
			operation: Uuid,
			pod_generation: NonZeroU64,
		) -> Result<()> {
			self.pod.note(format!("sending {}", pod_generation.get()));
			*self.sent.lock().unwrap() = Some((operation, pod_generation));
			Ok(())
		}

		async fn files(&self, _: &mut OutsideTx) -> std::result::Result<LocalFiles, SyncError> {
			let files = self.files.lock().unwrap();
			Ok(files
				.iter()
				.map(|(path, bytes)| {
					let sha256 = format!("{:x}", Sha256::digest(bytes));
					(path.clone(), bytes.clone(), sha256)
				})
				.collect())
		}

		async fn remove(&self, _: &mut OutsideTx, paths: Vec<String>) -> Result<()> {
			let mut files = self.files.lock().unwrap();
			files.retain(|path, _| !paths.contains(path));
			Ok(())
		}

		async fn save(&self, _: &mut OutsideTx, files: Vec<(String, Vec<u8>)>) -> Result<()> {
			self.files.lock().unwrap().extend(files);
			Ok(())
		}
	}

	const OPERATION: Uuid = Uuid::from_u128(9);

	async fn command(
		worker: &Worker,
		runner: &crate::registry::Runner,
		recovering: bool,
	) -> Result<AgentResult> {
		command_in(worker, runner, None, recovering).await
	}

	async fn command_in(
		worker: &Worker,
		runner: &crate::registry::Runner,
		cwd: Option<&str>,
		recovering: bool,
	) -> Result<AgentResult> {
		crate::database::test_root(async |outside| {
			let call = PodExecution {
				auth: worker.authority(),
				judge: false,
				operation_id: OPERATION,
				code: "make".into(),
				cwd: cwd.map(str::to_owned),
				timeout_seconds: None,
				recovering,
				started_in: worker.started_in,
			};
			run_command(worker, outside, runner, call).await
		})
		.await
	}

	/// The code of a call whose outcome is not certain, and what is quoted to the Agent.
	fn uncertain(result: &AgentResult) -> (&'static str, String) {
		let AgentResult::Uncertain { error, .. } = result else {
			panic!("{result:?}")
		};
		let mut authors = error.quotes().iter().map(Quote::author);
		assert!(authors.all(|by| *by == QuoteAuthor::Unrecorded));
		let quotes: Vec<_> = error.quotes().iter().map(Quote::text).collect();
		(error.code().as_str(), quotes.join(" "))
	}

	fn stdout(result: &AgentResult) -> &str {
		let AgentResult::Done { data } = result else {
			panic!("{result:?}")
		};
		data["stdout"].as_str().unwrap()
	}

	fn owned(files: &[(&str, &str)]) -> Vec<(String, String)> {
		files
			.iter()
			.map(|(path, text)| ((*path).into(), (*text).into()))
			.collect()
	}

	const BEFORE: [(&str, &str); 2] = [("kept.txt", "kept"), ("old.txt", "old")];

	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn a_command_that_ended_before_the_takeover_gives_its_result_and_files_on_reused_pod() {
		let pod = Pod::recording();
		let (runner, _front, _upstream) = runner_of(&pod).await;
		let first = Worker::first(&pod);
		let files = first.files.lock().unwrap().clone();
		command(&first, &runner, false).await.unwrap();
		let order = ["ensure 1", "sending 1", "run 1"];
		assert_eq!(pod.log(), order, "it is known before it is sent");
		// The Worker ended before it brought the files here.
		*first.files.lock().unwrap() = files;

		let second = first.next();
		let result = command(&second, &runner, true).await.unwrap();
		assert_eq!(stdout(&result), "ran on 1");
		assert_eq!(
			pod.log(),
			["ensure 1", "ask 1"],
			"rebinds the reused Pod and fetches result without re-running"
		);
		let after = [("kept.txt", "kept"), ("made.txt", "made on 1")];
		assert_eq!(second.texts(), owned(&after));
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn an_in_flight_command_interrupted_on_rebind_returns_outcome_unknown() {
		let pod = Pod::recording();
		let (runner, _front, _upstream) = runner_of(&pod).await;
		let first = Worker::first(&pod);
		crate::database::test_root(async |outside| {
			let pod_gen = first.ensure(outside, &runner).await.unwrap();
			first.sending(outside, OPERATION, pod_gen).await.unwrap();
		})
		.await;
		pod.journal.lock().unwrap().as_mut().unwrap().insert(
			(1, OPERATION.to_string()),
			json!({"operation_id": OPERATION, "status": "running"}),
		);
		pod.log();

		let second = first.next();
		let result = command(&second, &runner, true).await.unwrap();
		assert_eq!(uncertain(&result).0, "command_outcome_unknown");
		assert_eq!(pod.log(), ["ensure 1", "ask 1"]);
		assert_eq!(second.texts(), owned(&BEFORE));
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn a_command_that_never_arrived_runs_once_after_attaching() {
		let pod = Pod::recording();
		let (runner, _front, _upstream) = runner_of(&pod).await;
		let first = Worker::first(&pod);
		crate::database::test_root(async |outside| {
			let pod_gen = first.ensure(outside, &runner).await.unwrap();
			first.sending(outside, OPERATION, pod_gen).await.unwrap();
		})
		.await;
		pod.log();

		let second = first.next();
		let result = command(&second, &runner, true).await.unwrap();
		assert_eq!(stdout(&result), "ran on 1");
		let order = ["ensure 1", "ask 1", "sending 1", "run 1"];
		assert_eq!(pod.log(), order);
		let after = [("kept.txt", "kept"), ("made.txt", "made on 1")];
		assert_eq!(second.texts(), owned(&after));

		// The next Worker finds it where it ran.
		let result = command(&second.next(), &runner, true).await.unwrap();
		assert_eq!(stdout(&result), "ran on 1");
		assert_eq!(pod.log(), ["ensure 1", "ask 1"]);
	}

	#[rstest::rstest]
	#[case::the_first_of_its_run(None)]
	#[case::after_another_one(Some((Uuid::from_u128(8), NonZeroU64::MIN)))]
	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn a_command_that_was_never_sent_runs_without_asking_for_it(
		#[case] kept: Option<(Uuid, NonZeroU64)>,
	) {
		let pod = Pod::recording();
		let (runner, _front, _upstream) = runner_of(&pod).await;
		let worker = Worker::first(&pod).next();
		*worker.sent.lock().unwrap() = kept;
		let result = command(&worker, &runner, true).await.unwrap();
		assert_eq!(stdout(&result), "ran on 1");
		assert_eq!(pod.log(), ["ensure 1", "sending 1", "run 1"]);
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn an_untracked_command_from_a_former_version_does_not_run_again() {
		let pod = Pod::recording();
		let (runner, _front, _upstream) = runner_of(&pod).await;
		let mut worker = Worker::first(&pod);
		worker.started_in = None;
		let result = command(&worker.next(), &runner, true).await.unwrap();
		assert_eq!(uncertain(&result).0, "command_outcome_unknown");
		assert_eq!(pod.log(), ["ensure 1"]);
		assert_eq!(worker.texts(), owned(&BEFORE));
	}

	#[rstest::rstest]
	#[case::pod_discarded(Err("pod_discarded"))]
	#[case::stale_generation(Err("stale_generation"))]
	#[case::command_conflict(Err("command_conflict"))]
	#[case::interrupted(Ok("interrupted"))]
	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn a_command_on_a_replaced_pod_without_a_terminal_result_returns_outcome_unknown(
		#[case] answer: Answer,
	) {
		let pod = Pod::recording();
		let (runner, _front, _upstream) = runner_of(&pod).await;
		let first = Worker::first(&pod);
		*first.sent.lock().unwrap() = Some((OPERATION, NonZeroU64::MIN));
		let second = first.next();
		second.replace_pod();
		pod.next_answers.lock().unwrap().push_back(answer);
		let result = command(&second, &runner, true).await.unwrap();
		assert_eq!(uncertain(&result).0, "command_outcome_unknown");
		assert_eq!(pod.log(), ["ensure 2", "ask 1"]);
		assert_eq!(second.texts(), owned(&BEFORE));
	}

	/// The Worker after it settles the command then, and this one has nothing to say about it.
	#[rstest::rstest]
	#[case::after_attaching(&[Err("stale_generation")], &["ensure 1", "ask 1"])]
	#[case::while_it_waits(&[Ok("running"), Err("stale_generation")], &["ensure 1", "ask 1", "ask 1"])]
	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn a_worker_that_is_itself_replaced_does_not_call_the_outcome_unknown(
		#[case] answers: &[Answer],
		#[case] order: &[&str],
	) {
		let pod = Pod::recording();
		let (runner, _front, _upstream) = runner_of(&pod).await;
		let second = Worker::first(&pod).next();
		*second.sent.lock().unwrap() = Some((OPERATION, NonZeroU64::MIN));
		pod.next_answers.lock().unwrap().extend(answers);
		let error = command(&second, &runner, true).await.unwrap_err();
		let refusal = refused_with(&error);
		assert_eq!(refusal, Some(&ExecutionPodErrorCode::StaleGeneration));
		assert_eq!(pod.log(), order);
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn a_command_without_its_journal_does_not_run_again() {
		let pod = Pod::recording();
		let (runner, _front, _upstream) = runner_of(&pod).await;
		let first = Worker::first(&pod);
		let files = first.files.lock().unwrap().clone();
		command(&first, &runner, false).await.unwrap();
		*first.files.lock().unwrap() = files;
		*pod.journal.lock().unwrap() = None;
		pod.log();

		let second = first.next();
		let result = command(&second, &runner, true).await.unwrap();
		assert_eq!(uncertain(&result).0, "command_outcome_unknown");
		assert_eq!(pod.log(), ["ensure 1", "ask 1"]);
		assert_eq!(second.texts(), owned(&BEFORE));
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn a_command_whose_pod_was_replaced_says_that_its_files_are_lost() {
		let pod = Pod::recording();
		let (runner, _front, _upstream) = runner_of(&pod).await;
		let first = Worker::first(&pod);
		let files = first.files.lock().unwrap().clone();
		command(&first, &runner, false).await.unwrap();
		*first.files.lock().unwrap() = files;
		let second = first.next();
		second.replace_pod();
		pod.log();

		let result = command(&second, &runner, true).await.unwrap();
		let (code, quoted) = uncertain(&result);
		assert_eq!(code, "command_files_lost");
		assert!(quoted.contains("ran on 1"), "{quoted}");
		assert_eq!(pod.log(), ["ensure 2", "ask 1"]);
		assert_eq!(second.texts(), owned(&BEFORE));
	}

	/// Regression: the old name of a renamed file was deleted here, and a first batch saved, before
	/// the file had come under its new name.
	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn a_pod_that_is_lost_while_its_files_are_read_changes_nothing_here() {
		let pod = Pod::recording();
		let (runner, _front, _upstream) = runner_of(&pod).await;
		let first = Worker::first(&pod);
		let files = first.files.lock().unwrap().clone();
		command(&first, &runner, false).await.unwrap();
		*first.files.lock().unwrap() = files;
		{
			// It ran `mv old.txt renamed.txt`, and made more than stays in memory.
			let mut there = pod.files.lock().unwrap();
			assert!(!there.contains_key("old.txt"));
			there.insert("made.txt".into(), vec![b'x'; SAVE_AT_BYTES]);
			there.insert("renamed.txt".into(), b"old".to_vec());
		}
		*pod.lost_at.lock().unwrap() = Some("renamed.txt".into());
		pod.log();

		let second = first.next();
		let result = command(&second, &runner, true).await.unwrap();
		let (code, quoted) = uncertain(&result);
		assert_eq!(code, "command_files_lost");
		assert!(quoted.contains("ran on 1"), "{quoted}");
		assert_eq!(pod.log(), ["ensure 1", "ask 1"]);
		assert_eq!(second.texts(), owned(&BEFORE));
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn files_that_do_not_stay_in_memory_arrive_whole() {
		let pod = Arc::new(Pod::default());
		let (runner, _front, _upstream) = runner_of(&pod).await;
		let mut worker = Worker::first(&pod);
		let dir = tempfile::tempdir().unwrap();
		let needed = (SAVE_AT_BYTES * 4 + SAVE_AT_BYTES / 2) as u64;
		worker.spool = WorkerSpool::new(dir.path().to_owned(), needed).unwrap();
		let there: BTreeMap<String, Vec<u8>> = [
			("a", SAVE_AT_BYTES / 2),
			("b", 0),
			("c", SAVE_AT_BYTES),
			("d", 3 * SAVE_AT_BYTES),
			("e", 7),
		]
		.map(|(path, size)| (path.to_owned(), path.repeat(size).into_bytes()))
		.into();
		pod.files.lock().unwrap().clone_from(&there);
		crate::database::test_root(async |outside| {
			let known = inventory(&worker, outside).await.unwrap();
			let pod_gen = NonZeroU64::MIN;
			let other = worker.spool.try_create("other", 1, "test").unwrap();
			let before = worker.texts();
			let error=sync_from_pod(&worker, outside, &runner, pod_gen, &known).await.unwrap_err();
assert!(matches!(&error,SyncError::Other(Error::Unavailable(reason)) if reason.contains("worker_spool")),"{error:?}");
			assert_eq!(worker.texts(), before);
			assert_eq!(worker.spool.snapshot().used_bytes, 1);
			assert_eq!(dir.path().read_dir().unwrap().count(), 0);
			drop(other);
			sync_from_pod(&worker, outside, &runner, pod_gen, &known)
				.await
				.unwrap();
		})
		.await;
		assert_eq!(*worker.files.lock().unwrap(), there);
		assert_eq!(worker.spool.snapshot().used_bytes, 0);
		assert_eq!(dir.path().read_dir().unwrap().count(), 0);
	}

	/// Regression: the refusal ended the call as an error. So every next Worker sent the same
	/// command again, and the Agent never read why.
	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn a_command_that_the_runner_refuses_as_invalid_is_answered_to_the_agent() {
		let pod = Pod::recording();
		let (runner, _front, _upstream) = runner_of(&pod).await;
		let first = Worker::first(&pod);
		let result = command_in(&first, &runner, Some("/etc"), false).await;
		assert_eq!(pod.log(), ["ensure 1", "sending 1", "refuse 1"]);
		let refused = |result: Result<AgentResult>| {
			let AgentResult::Rejected { error, .. } = result.unwrap() else {
				panic!("the command was not rejected")
			};
			assert_eq!(error.code().as_str(), "command_invalid");
			assert_eq!(error.may_have_run(), Some(false));
			let quotes = error.quotes();
			assert_eq!(quotes.len(), 1);
			assert_eq!(*quotes[0].author(), QuoteAuthor::Unrecorded);
			assert_eq!(quotes[0].text(), "invalid_request");
		};
		refused(result);
		assert_eq!(first.texts(), owned(&BEFORE));

		// The Worker ended before it kept that answer.
		let result = command_in(&first.next(), &runner, Some("/etc"), true).await;
		let order = ["ensure 1", "ask 1", "sending 1", "refuse 1"];
		assert_eq!(pod.log(), order);
		refused(result);
	}

	/// Regression: such a file was left out, and the former one deleted, without a word.
	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn a_file_over_the_limit_is_named_and_changes_nothing_here() {
		let pod = Pod::recording();
		let (runner, _front, _upstream) = runner_of(&pod).await;
		let worker = Worker::first(&pod);
		// The command also deletes old.txt, and grows a file that was here before.
		let size = MAX_SYNC_FILE_BYTES + 1;
		pod.huge.lock().unwrap().insert("made.txt".into(), size);
		worker
			.files
			.lock()
			.unwrap()
			.insert("made.txt".into(), b"small".to_vec());
		let before = worker.texts();

		let result = command(&worker, &runner, false).await.unwrap();
		let AgentResult::Failed { error, .. } = &result else {
			panic!("{result:?}")
		};
		assert_eq!(error.code().as_str(), "scratch_file_too_large");
		assert_eq!(error.may_have_run(), Some(true));
		let mut authors = error.quotes().iter().map(Quote::author);
		assert!(authors.all(|by| *by == QuoteAuthor::Unrecorded));
		let quoted: Vec<_> = error.quotes().iter().map(Quote::text).collect();
		let words = format!(
			"made.txt has {size} bytes. A file in the Scratch Space can have up to 67108864 bytes (64 MiB)."
		);
		assert_eq!(quoted[0], words);
		assert!(quoted[1].contains("ran on 1"), "{quoted:?}");
		assert_eq!(worker.texts(), before);

		// Once it is small enough, everything comes, also what only the Pod has.
		pod.huge.lock().unwrap().clear();
		pod.files
			.lock()
			.unwrap()
			.insert("only-there.txt".into(), b"there".to_vec());
		command(&worker, &runner, false).await.unwrap();
		let after = [
			("kept.txt", "kept"),
			("made.txt", "made on 1"),
			("only-there.txt", "there"),
		];
		assert_eq!(worker.texts(), owned(&after));
	}

	/// Regression: the Agent read that nothing had run.
	#[test]
	fn files_that_are_refused_after_a_command_do_not_deny_that_it_ran() {
		let result: CommandResult = serde_json::from_value(json!({
			"operation_id": OPERATION,
			"status": "completed",
			"exit_code": 3,
		}))
		.unwrap();
		let refused = SyncError::Other(Error::Invalid("Invalid private path".into()));
		let AgentResult::Failed { error, .. } = not_saved(refused, &result).unwrap() else {
			panic!("the call ended")
		};
		assert_eq!(error.code().as_str(), "command_files_refused");
		assert_eq!(error.may_have_run(), Some(true));
		let mut authors = error.quotes().iter().map(Quote::author);
		assert!(authors.all(|by| *by == QuoteAuthor::Unrecorded));
		let quoted: Vec<_> = error.quotes().iter().map(Quote::text).collect();
		assert!(quoted[0].contains("Invalid private path"), "{quoted:?}");
		assert!(quoted[1].contains("\"exit_code\":3"), "{quoted:?}");
		let outage = SyncError::Other(Error::Unavailable("connection reset".into()));
		not_saved(outage, &result).unwrap_err();
	}

	/// A Run at work with an empty Scratch Space.
	async fn run_at_work(
		store: &Store,
		outside: &mut OutsideTx,
		ws: WorkspaceId,
		person: aidash_domain::ids::IdentityId,
	) -> RunAuthority {
		use aidash_domain::task::{GoalText, NewTask, TaskLimits};
		use aidash_harness::recovery::ScratchStorage;

		let agent = crate::testing::hire(store, outside, ws, "writer", "Tidy the files.").await;
		let auth = store
			.transact(outside, ws, |state, now| {
				let new = NewTask {
					id: Uuid::new_v4().into(),
					workspace_id: ws,
					requester: person,
					title: "Tidy".into(),
					goal: GoalText::parse("Tidy the files.")?,
					limits: TaskLimits {
						initial_participants: 1,
						..Default::default()
					},
					duty_event_id: None,
				};
				let task = state.start_task(new, &[agent], now)?;
				let run = *state.task(task)?.runs.keys().next().unwrap();
				state.acquire(task, run, "worker", chrono::Duration::minutes(5), now)
			})
			.await
			.unwrap();
		store.mount(outside, auth, None).await.unwrap();
		auth
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn pod_command_file_deletion_and_rename_remove_stale_local_scratch_files_across_paged_manifests()
	 {
		use crate::database::test_root;

		let (_db, store, ws, person) = crate::testing::workspace().await;
		let pod = Arc::new(Pod::default());
		let (runner, _front, _upstream) = runner_of(&pod).await;
		test_root(async |outside| {
			let auth = run_at_work(&store, outside, ws, person).await;
			let host = host_of(&store, auth);
			let before = [
				("a.txt", "a"),
				("b/old.txt", "moves"),
				("c.txt", "c"),
				("d.txt", "goes"),
				("z.txt", "last page"),
			];
			for (path, text) in before {
				scratch::save(&store, outside, auth, path, text.into())
					.await
					.unwrap();
			}
			let known = sync_to_pod(&host, outside, &runner, NonZeroU64::MIN)
				.await
				.unwrap();
			assert_eq!(known.len(), before.len());
			{
				let mut files = pod.files.lock().unwrap();
				assert_eq!(files.len(), before.len());
				// rm d.txt; mv b/old.txt new.txt; echo changed > z.txt
				files.remove("d.txt").unwrap();
				let moved = files.remove("b/old.txt").unwrap();
				files.insert("new.txt".into(), moved);
				files.insert("z.txt".into(), b"changed".to_vec());
			}
			sync_from_pod(&host, outside, &runner, NonZeroU64::MIN, &known)
				.await
				.unwrap();
			let left: Vec<_> = host
				.files(outside)
				.await
				.unwrap()
				.into_iter()
				.map(|(path, bytes, _)| (path, String::from_utf8(bytes).unwrap()))
				.collect();
			let expected = [
				("a.txt", "a"),
				("c.txt", "c"),
				("new.txt", "moves"),
				("z.txt", "changed"),
			]
			.map(|(path, text)| (path.to_owned(), text.to_owned()));
			assert_eq!(left, expected);
			let root = scratch::volume(&store, outside, auth).await.unwrap();
			assert!(!root.join("b").exists(), "the emptied directory goes too");
		})
		.await;
	}

	/// Regression: a file that had grown past the limit here was left out of the sync, so the small
	/// one that the Pod still had came back over it.
	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn a_file_that_grew_over_the_limit_here_stops_the_command_and_stays() {
		let (_db, store, ws, person) = crate::testing::workspace().await;
		let pod = Pod::recording();
		let (runner, _front, _upstream) = runner_of(&pod).await;
		crate::database::test_root(async |outside| {
			let auth = run_at_work(&store, outside, ws, person).await;
			let host = host_of(&store, auth);
			let before = [("sub/x.bin", "small"), ("kept.txt", "kept")];
			for (path, text) in before {
				scratch::save(&store, outside, auth, path, text.into())
					.await
					.unwrap();
			}
			*pod.live.lock().unwrap() = 1;
			sync_to_pod(&host, outside, &runner, NonZeroU64::MIN).await.unwrap();
			let there = pod.files.lock().unwrap().clone();

			let size = MAX_SYNC_FILE_BYTES + 1;
			let root = scratch::volume(&store, outside, auth).await.unwrap();
			let grown = root.join("sub/x.bin");
			fs::write(&grown, "grown").unwrap();
			let file = fs::File::options().write(true).open(&grown).unwrap();
			file.set_len(size).unwrap();
			fs::write(root.join("kept.txt"), "changed here").unwrap();
			let call = PodExecution {
				auth,
				judge: false,
				operation_id: OPERATION,
				code: "make".into(),
				cwd: None,
				timeout_seconds: None,
				recovering: false,
				started_in: Some(auth.generation),
			};
			let result = run_command(&host, outside, &runner, call).await;
			assert_eq!(fs::metadata(&grown).unwrap().len(), size);
			assert!(!pod.log().iter().any(|what| what.starts_with("run")));
			assert_eq!(*pod.files.lock().unwrap(), there, "nothing went to the Pod");
			assert_eq!(host.sent_to(outside, OPERATION).await.unwrap(), None);

			let result = result.unwrap();
			let AgentResult::Rejected { error, .. } = &result else {
				panic!("{result:?}")
			};
			assert_eq!(error.code().as_str(), "scratch_file_too_large");
			assert_eq!(error.may_have_run(), Some(false));
			let quotes = error.quotes();
			assert_eq!(quotes.len(), 1);
			assert_eq!(*quotes[0].author(), QuoteAuthor::Unrecorded);
			let words = format!(
				"sub/x.bin has {size} bytes. A file in the Scratch Space can have up to 67108864 bytes (64 MiB)."
			);
			assert_eq!(quotes[0].text(), words);
		})
		.await;
	}

	fn host_of(store: &Store, auth: RunAuthority) -> RunHost<'_> {
		RunHost {
			store,
			auth,
			judge: false,
		}
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn the_context_of_the_run_keeps_where_a_command_went() {
		let (_db, store, ws, person) = crate::testing::workspace().await;
		crate::database::test_root(async |outside| {
			let auth = run_at_work(&store, outside, ws, person).await;
			let host = host_of(&store, auth);
			assert_eq!(host.sent_to(outside, OPERATION).await.unwrap(), None);
			host.sending(outside, OPERATION, NonZeroU64::MIN)
				.await
				.unwrap();
			let sent = host.sent_to(outside, OPERATION).await.unwrap();
			assert_eq!(sent, Some(NonZeroU64::MIN));
			let other = host.sent_to(outside, Uuid::from_u128(8)).await.unwrap();
			assert_eq!(other, None);
			let kept: Option<Value> = store
				.read_workspace(outside, ws, move |state, _| {
					state.task(auth.task_id)?.kept(auth.run_id, "pod_command")
				})
				.await
				.unwrap();
			let expected = json!({"id": OPERATION, "pod_generation": 1});
			assert_eq!(kept, Some(expected));

			// A Worker that lost the Run records nothing, and gets no lease of any Pod.
			let generation = auth.generation.next().unwrap();
			let stranger = host_of(&store, RunAuthority { generation, ..auth });
			stranger
				.sending(outside, OPERATION, NonZeroU64::MIN)
				.await
				.unwrap_err();
			stranger
				.lease(outside, NonZeroU64::MIN)
				.await
				.err()
				.unwrap();
		})
		.await;
	}

	fn many(content: &str) -> BTreeMap<String, Vec<u8>> {
		(0..12)
			.map(|at| (format!("out/{at:02}.txt"), content.as_bytes().to_vec()))
			.collect()
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn a_sync_waits_for_no_lock_of_somebody_else() {
		use crate::database::test_root;

		let (_db, store, ws, person) = crate::testing::workspace().await;
		let pod = Arc::new(Pod::default());
		let (runner, _front, _upstream) = runner_of(&pod).await;
		let auth = test_root(async |outside| {
			let auth = run_at_work(&store, outside, ws, person).await;
			scratch::save(&store, outside, auth, "mine.txt", b"mine".to_vec())
				.await
				.unwrap();
			auth
		})
		.await;
		let host = host_of(&store, auth);
		let rival = crate::testing::rival(&store, ws).await;
		test_root(async |outside| {
			let limit = Duration::from_secs(20);
			tokio::time::timeout(limit, scratch::volume(&store, outside, auth))
				.await
				.expect("a look at the volume waited for the lock")
				.unwrap();
			let known =
				tokio::time::timeout(limit, sync_to_pod(&host, outside, &runner, NonZeroU64::MIN))
					.await
					.expect("a sync to the Pod waited for the lock")
					.unwrap();
			assert!(pod.files.lock().unwrap().contains_key("mine.txt"));
			*pod.files.lock().unwrap() = many("made");
			let back = sync_from_pod(&host, outside, &runner, NonZeroU64::MIN, &known);
			tokio::time::timeout(limit, back)
				.await
				.expect("a sync from the Pod waited for the lock")
				.unwrap();
			let left = host.files(outside).await.unwrap();
			let left: BTreeMap<_, _> = left.into_iter().map(|file| (file.0, file.1)).collect();
			assert_eq!(left, many("made"));
		})
		.await;
		rival.rollback().await.unwrap();
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn a_sync_of_many_files_checks_the_volume_twice_and_stays_in_it() {
		use crate::database::test_root;
		use std::sync::atomic::Ordering::Relaxed;

		let (_db, store, ws, person) = crate::testing::workspace().await;
		let pod = Arc::new(Pod::default());
		let (runner, _front, _upstream) = runner_of(&pod).await;
		test_root(async |outside| {
			let auth = run_at_work(&store, outside, ws, person).await;
			let host = host_of(&store, auth);
			let nothing = Inventory::new();
			*pod.files.lock().unwrap() = many("made");
			store.volume_checks.store(0, Relaxed);
			sync_from_pod(&host, outside, &runner, NonZeroU64::MIN, &nothing)
				.await
				.unwrap();
			assert_eq!(store.volume_checks.load(Relaxed), 2);
			let root = scratch::volume(&store, outside, auth).await.unwrap();
			assert_eq!(fs::read_dir(root.join("out")).unwrap().count(), 12);

			// A name from the Pod never leads out of the volume.
			let elsewhere = tempfile::tempdir().unwrap();
			#[cfg(unix)]
			std::os::unix::fs::symlink(elsewhere.path(), root.join("link")).unwrap();
			for path in ["link/file", "../file"] {
				*pod.files.lock().unwrap() = [(path.to_owned(), b"escape".to_vec())].into();
				sync_from_pod(&host, outside, &runner, NonZeroU64::MIN, &nothing)
					.await
					.unwrap_err();
			}
			assert_eq!(fs::read_dir(elsewhere.path()).unwrap().count(), 0);
			assert!(!root.parent().unwrap().join("file").exists());

			// Nor does a file arrive under an authority that no longer holds.
			let stranger = RunAuthority {
				generation: ExecutionGeneration::try_from(auth.generation.get() + 1).unwrap(),
				..auth
			};
			let late = vec![("late.txt".to_owned(), b"late".to_vec())];
			scratch::save_all(&store, outside, stranger, late)
				.await
				.unwrap_err();
			assert!(!root.join("late.txt").exists());
		})
		.await;
	}
}
