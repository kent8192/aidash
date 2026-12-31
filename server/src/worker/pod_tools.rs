//! gVisor ExecutionPod command, Python, and enabled Plugin stdio MCP adapters for a leased Run.
use super::{binding::plugin_package, scratch};
use crate::Store;
use aidash_application::{
	Error, OutsideTx, Result,
	plugin_stdio::StdioSessions,
	ports::tools::{PluginServer, SessionScope, StdioPluginHost, StdioPluginSessions},
};
use aidash_domain::{
	ForbiddenReason, RunAuthority, RunKind,
	agent_plugin::{McpServer, PluginFile, schema_digest},
	ids::PluginId,
	provider::ToolSpec,
};
use aidash_integrations::runner::{PluginAccess, PluginAction, PodLease, RunnerRefusal, StdioHost};
use aidash_runner_protocol::{
	CommandCode, CommandRequest, CommandResult, EgressCredential, ExecutionPodErrorCode,
	FileManifestRequest, FileReadRequest, FileWriteRequest,
};
use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use std::{
	collections::{BTreeMap, HashMap},
	fs,
	path::Path,
	sync::{Arc, Mutex, OnceLock},
	time::{Duration, Instant},
};
use uuid::Uuid;

const CHUNK_BYTES: usize = 1024 * 1024;
const MAX_SYNC_FILE_BYTES: u64 = 64 * 1024 * 1024;
/// How much of a sync from the Pod stays in memory before it goes to the disk.
const SAVE_AT_BYTES: usize = 128 * 1024 * 1024;
const POLL_INTERVAL: Duration = Duration::from_millis(300);
/// How long the file requests of one sync share a look at the Run, which reads its whole Workspace.
/// The Runner is asked for no more than 30 seconds on one lease either.
const LEASE_SHARED_FOR: Duration = Duration::from_secs(5);

fn denied() -> Error {
	Error::ForbiddenBecause(ForbiddenReason::WrongScope)
}

/// Size and SHA-256 by path.
type Inventory = BTreeMap<String, (u64, String)>;
type LocalFiles = Vec<(String, Vec<u8>, String)>;

fn walk_local_dir(root: &Path, current: &Path, out: &mut LocalFiles) -> Result<()> {
	let entries = match fs::read_dir(current) {
		Ok(entries) => entries,
		Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
		Err(err) => return Err(Error::Port(Box::new(err))),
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
			let bytes = fs::read(&path).map_err(|err| Error::Port(Box::new(err)))?;
			if (bytes.len() as u64) <= MAX_SYNC_FILE_BYTES {
				let digest = format!("{:x}", Sha256::digest(&bytes));
				out.push((rel, bytes, digest));
			}
		}
	}
	Ok(())
}

fn collect_local_files(root: &Path) -> Result<LocalFiles> {
	let mut out = Vec::new();
	walk_local_dir(root, root, &mut out)?;
	out.sort_by(|a, b| a.0.cmp(&b.0));
	Ok(out)
}

async fn live_lease(
	store: &Store,
	outside: &mut OutsideTx,
	auth: RunAuthority,
	judge: bool,
) -> Result<PodLease> {
	store
		.read_workspace(outside, auth.workspace_id, move |state, now| {
			let run = state.admit(auth, now)?;
			if (run.role_kind == RunKind::GoalJudge) != judge {
				return Err(denied());
			}
			let expires_at = run
				.lease_expires_at
				.filter(|end| *end > now)
				.unwrap_or_else(|| now + chrono::Duration::minutes(1));
			Ok(crate::registry::pod_lease_at(
				SessionScope::Run(auth),
				expires_at,
			))
		})
		.await
}

/// The lease of the requests of one sync.
struct SyncLease {
	auth: RunAuthority,
	judge: bool,
	last: Option<(Instant, PodLease)>,
}

impl SyncLease {
	fn new(auth: RunAuthority, judge: bool) -> Self {
		Self {
			auth,
			judge,
			last: None,
		}
	}

	async fn current(&mut self, store: &Store, outside: &mut OutsideTx) -> Result<PodLease> {
		if let Some((asked, lease)) = self.last
			&& asked.elapsed() < LEASE_SHARED_FOR
		{
			return Ok(lease);
		}
		let asked = Instant::now();
		let lease = live_lease(store, outside, self.auth, self.judge).await?;
		self.last = Some((asked, lease));
		Ok(lease)
	}
}

/// Every file in the Pod's Scratch Space. The Runner answers in pages, and only the whole list can
/// tell that a file is gone.
async fn remote_files(
	store: &Store,
	outside: &mut OutsideTx,
	runner: &crate::registry::Runner,
	leases: &mut SyncLease,
) -> Result<Inventory> {
	let mut files = Inventory::new();
	let mut after = None;
	loop {
		let lease = leases.current(store, outside).await?;
		let page = runner
			.http
			.pod(&lease)
			.file_manifest(
				outside,
				&FileManifestRequest {
					scratch_space_id: leases.auth.run_id.to_string(),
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

async fn local_files(
	store: &Store,
	outside: &mut OutsideTx,
	auth: RunAuthority,
) -> Result<LocalFiles> {
	let root = scratch::volume(store, outside, auth).await?;
	outside
		.exclusive(async || {
			tokio::task::spawn_blocking(move || collect_local_files(&root))
				.await
				.map_err(|err| Error::Port(Box::new(err)))?
		})
		.await
}

async fn sync_to_pod(
	store: &Store,
	outside: &mut OutsideTx,
	runner: &crate::registry::Runner,
	auth: RunAuthority,
	judge: bool,
) -> Result<Inventory> {
	let local = local_files(store, outside, auth).await?;
	let run = auth.run_id.to_string();
	let mut leases = SyncLease::new(auth, judge);
	let mut known = remote_files(store, outside, runner, &mut leases).await?;
	for (path, bytes, sha256) in local {
		let size = bytes.len() as u64;
		if known.get(&path) == Some(&(size, sha256.clone())) {
			continue;
		}
		let mut offset = 0usize;
		loop {
			let end = (offset + CHUNK_BYTES).min(bytes.len());
			let final_chunk = end == bytes.len();
			let lease = leases.current(store, outside).await?;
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
				return Err(Error::Conflict("Incomplete Scratch sync to Pod".into()));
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

async fn sync_from_pod(
	store: &Store,
	outside: &mut OutsideTx,
	runner: &crate::registry::Runner,
	auth: RunAuthority,
	judge: bool,
	known: &Inventory,
) -> Result<()> {
	let run = auth.run_id.to_string();
	let mut leases = SyncLease::new(auth, judge);
	let remote = remote_files(store, outside, runner, &mut leases).await?;
	// Before anything is saved, because a directory may have taken the place of a file. A file that
	// grew too large to copy goes too: its former content must not come back into the Pod.
	let stale = known
		.keys()
		.filter(|path| {
			is_listed(path)
				&& remote
					.get(*path)
					.is_none_or(|(size, _)| *size > MAX_SYNC_FILE_BYTES)
		})
		.cloned()
		.collect();
	scratch::remove(store, outside, auth, stale).await?;
	let mut fetched = Vec::new();
	let mut held = 0;
	for (path, (size, sha256)) in remote {
		if !is_listed(&path)
			|| size > MAX_SYNC_FILE_BYTES
			|| known.get(&path) == Some(&(size, sha256))
		{
			continue;
		}
		let mut bytes = Vec::with_capacity(size as usize);
		let mut offset = 0u64;
		loop {
			let lease = leases.current(store, outside).await?;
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
			scratch::save_all(store, outside, auth, std::mem::take(&mut fetched)).await?;
			held = 0;
		}
	}
	scratch::save_all(store, outside, auth, fetched).await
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

/// Whether the Runner knows of no such command, so that it can start now. Any other failure leaves
/// open what the command did already, and the next recovery asks again.
fn never_started(error: &Error) -> bool {
	RunnerRefusal::of(error)
		.is_some_and(|refusal| refusal.code == ExecutionPodErrorCode::CommandNotFound)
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
}

pub(super) async fn execute_command(
	store: &Store,
	outside: &mut OutsideTx,
	call: PodExecution,
) -> Result<Value> {
	let PodExecution {
		auth,
		judge,
		operation_id,
		code,
		cwd,
		timeout_seconds,
		recovering,
	} = call;
	let runner = crate::registry::Runner::configured()
		.await?
		.ok_or_else(|| Error::Unavailable("Runner disabled".into()))?;
	let lease = live_lease(store, outside, auth, judge).await?;
	runner.ensure_pod(store, outside, &lease, 4).await?;
	let op_id = operation_id.to_string();
	let run = auth.run_id.get().to_string();
	// A Goal judge checks what the others made and has no network.
	let proxy_credential = if judge {
		None
	} else {
		crate::egress::pod_credential(store, outside, auth).await?
	};
	let request = CommandRequest {
		operation_id: op_id.clone(),
		scratch_space_id: run.clone(),
		run_id: run,
		code: CommandCode::Script(code),
		expected_session_id: None,
		cwd,
		duty_thread_id: None,
		timeout_seconds: Some(timeout_seconds.unwrap_or(120).clamp(1, 300)),
		background: false,
		notify_on_exit: false,
		proxy_credential,
	};
	let (known, mut result) = if recovering {
		let lease = live_lease(store, outside, auth, judge).await?;
		match runner.http.pod(&lease).result(outside, &op_id).await {
			// The command got every local file before it started, so one that the Pod has no more was
			// deleted by it.
			Ok(existing) => {
				let known = local_files(store, outside, auth)
					.await?
					.into_iter()
					.map(|(path, bytes, sha256)| (path, (bytes.len() as u64, sha256)))
					.collect();
				(known, existing)
			}
			Err(error) if !never_started(&error) => return Err(error),
			Err(_) => {
				let known = sync_to_pod(store, outside, &runner, auth, judge).await?;
				let lease = live_lease(store, outside, auth, judge).await?;
				let started = runner.http.pod(&lease).execute(outside, &request).await?;
				(known, started)
			}
		}
	} else {
		let known = sync_to_pod(store, outside, &runner, auth, judge).await?;
		let lease = live_lease(store, outside, auth, judge).await?;
		let started = runner.http.pod(&lease).execute(outside, &request).await?;
		(known, started)
	};
	while matches!(
		result.status.as_str(),
		"running" | "waiting" | "queued" | "starting" | "stopping"
	) {
		tokio::time::sleep(POLL_INTERVAL).await;
		let lease = live_lease(store, outside, auth, judge).await?;
		result = runner.http.pod(&lease).result(outside, &op_id).await?;
	}
	// The memory limit ended the whole Pod, so there is nothing to copy. The Agent must still learn why.
	if !ended_the_pod(&result) {
		sync_from_pod(store, outside, &runner, auth, judge, &known).await?;
	}
	Ok(format_command_result(&result))
}

pub(super) async fn execute_python(
	store: &Store,
	outside: &mut OutsideTx,
	mut call: PodExecution,
) -> Result<Value> {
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
			return Ok((crate::registry::pod_lease(scope), None));
		}
		let id_str = self.plugin_id.to_string();
		let auth = self.auth;
		let lease = self
			.store
			.read_workspace(outside, auth.workspace_id, move |state, now| {
				let run = state.participant(auth, now)?;
				if !state.definition(run)?.agent.uses.plugins.contains(&id_str) {
					return Err(denied());
				}
				let expires_at = run
					.lease_expires_at
					.filter(|end| *end > now)
					.unwrap_or_else(|| now + chrono::Duration::minutes(1));
				Ok(crate::registry::pod_lease_at(scope, expires_at))
			})
			.await?;
		let (loaded, _) = plugin_package(&self.store, outside, auth, self.plugin_id).await?;
		if loaded.manifest.name != server.plugin
			|| loaded.digest != server.digest
			|| !loaded.servers.contains_key(&server.server)
		{
			return Err(denied());
		}
		let mut ensured = self.ensured.lock().await;
		if let Some(target) = pod_ensure_target(*ensured, &lease, &action) {
			self.runner
				.ensure_pod(&self.store, outside, &lease, 4)
				.await?;
			*ensured = Some(target);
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
) -> Result<Option<Value>> {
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
				return Ok(Some(answer));
			}
		}
	}
	Ok(None)
}

#[cfg(test)]
mod tests {
	use super::*;
	use aidash_application::ports::WorkspaceRepository;
	use aidash_domain::ids::{ExecutionGeneration, RunId, TaskId, WorkspaceId};
	use chrono::Utc;
	use std::num::NonZeroU64;

	fn sample_lease(generation: i64) -> PodLease {
		let auth = RunAuthority {
			workspace_id: WorkspaceId::from(Uuid::from_u128(1)),
			task_id: TaskId::from(Uuid::from_u128(2)),
			run_id: RunId::from(Uuid::from_u128(3)),
			generation: ExecutionGeneration::try_from(generation).unwrap(),
		};
		crate::registry::pod_lease_at(SessionScope::Run(auth), Utc::now())
	}

	#[test]
	fn pod_ensure_runs_before_plugin_file_upload_and_re_ensures_only_on_new_generation() {
		let gen1 = sample_lease(1);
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

		let gen2 = sample_lease(2);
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

	/// The Scratch Space of one Pod, which lists two files at a time.
	#[derive(Default)]
	struct Pod(Mutex<BTreeMap<String, Vec<u8>>>);

	impl Pod {
		const PAGE: usize = 2;

		fn answer(&self, action: &str, ask: &Value) -> Value {
			let mut files = self.0.lock().unwrap();
			match action {
				"manifest" => {
					let after = ask["after"].as_str().unwrap_or_default();
					let mut left = files.iter().filter(|(path, _)| path.as_str() > after);
					let page: Vec<_> = left
						.by_ref()
						.take(Self::PAGE)
						.map(|(path, bytes)| {
							let sha256 = format!("{:x}", Sha256::digest(bytes));
							json!({"path": path, "size": bytes.len(), "sha256": sha256})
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
					let bytes = &files[ask["path"].as_str().unwrap()];
					let size = bytes.len();
					json!({"data": STANDARD.encode(bytes), "size": size, "next_offset": size, "eof": true})
				}
				other => panic!("unexpected {other}"),
			}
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
		for action in ["manifest", "read", "write"] {
			let pod = pod.clone();
			let route = regex::Regex::new(&format!("/files/{action}$")).unwrap();
			upstream.handle(rest::post(route).respond_with(move |request| {
				let mut ask: Value = request.body_json().unwrap();
				if let Some(inner) = ask.get_mut("request") {
					ask = inner.take();
				}
				MockResponse::json(pod.answer(action, &ask))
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
			let known = sync_to_pod(&store, outside, &runner, auth, false)
				.await
				.unwrap();
			assert_eq!(known.len(), before.len());
			{
				let mut files = pod.0.lock().unwrap();
				assert_eq!(files.len(), before.len());
				// rm d.txt; mv b/old.txt new.txt; echo changed > z.txt
				files.remove("d.txt").unwrap();
				let moved = files.remove("b/old.txt").unwrap();
				files.insert("new.txt".into(), moved);
				files.insert("z.txt".into(), b"changed".to_vec());
			}
			sync_from_pod(&store, outside, &runner, auth, false, &known)
				.await
				.unwrap();
			let left: Vec<_> = local_files(&store, outside, auth)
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
		let rival = crate::testing::rival(&store, ws).await;
		test_root(async |outside| {
			let limit = Duration::from_secs(20);
			tokio::time::timeout(limit, scratch::volume(&store, outside, auth))
				.await
				.expect("a look at the volume waited for the lock")
				.unwrap();
			let known =
				tokio::time::timeout(limit, sync_to_pod(&store, outside, &runner, auth, false))
					.await
					.expect("a sync to the Pod waited for the lock")
					.unwrap();
			assert!(pod.0.lock().unwrap().contains_key("mine.txt"));
			*pod.0.lock().unwrap() = many("made");
			let back = sync_from_pod(&store, outside, &runner, auth, false, &known);
			tokio::time::timeout(limit, back)
				.await
				.expect("a sync from the Pod waited for the lock")
				.unwrap();
			let left = local_files(&store, outside, auth).await.unwrap();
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
			let nothing = Inventory::new();
			*pod.0.lock().unwrap() = many("made");
			store.volume_checks.store(0, Relaxed);
			sync_from_pod(&store, outside, &runner, auth, false, &nothing)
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
				*pod.0.lock().unwrap() = [(path.to_owned(), b"escape".to_vec())].into();
				sync_from_pod(&store, outside, &runner, auth, false, &nothing)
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
