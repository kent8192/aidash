//! gVisor ExecutionPod command, Python, and enabled Plugin stdio MCP adapters for a leased Run.
use super::{binding, scratch};
use crate::Store;
use aidash_application::{
	Error, OutsideTx, Result,
	plugin_stdio::StdioSessions,
	plugins::PluginRepository,
	ports::{
		WorkspaceRepository,
		tools::{PluginServer, SessionScope, StdioPluginHost, StdioPluginSessions},
	},
};
use aidash_domain::{
	ForbiddenReason, RunAuthority, RunKind, TaskRun,
	agent_plugin::{LoadedPlugin, McpServer, PluginFile, schema_digest},
	ids::PluginId,
	provider::ToolSpec,
};
use aidash_integrations::runner::{PluginAccess, PluginAction, PodLease, StdioHost};
use aidash_runner_protocol::{
	CommandRequest, CommandResult, EgressCredential, FileManifestRequest, FileReadRequest,
	FileWriteRequest,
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
	time::Duration,
};
use uuid::Uuid;

const CHUNK_BYTES: usize = 1024 * 1024;
const MAX_SYNC_FILE_BYTES: u64 = 64 * 1024 * 1024;
const POLL_INTERVAL: Duration = Duration::from_millis(300);

fn denied() -> Error {
	Error::ForbiddenBecause(ForbiddenReason::WrongScope)
}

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
		.transact(outside, auth.workspace_id, move |state, now| {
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

async fn sync_to_pod(
	store: &Store,
	outside: &mut OutsideTx,
	runner: &crate::registry::Runner,
	auth: RunAuthority,
	judge: bool,
) -> Result<BTreeMap<String, (u64, String)>> {
	let root = scratch::volume(store, outside, auth).await?;
	let local = outside
		.exclusive(async || {
			tokio::task::spawn_blocking(move || collect_local_files(&root))
				.await
				.map_err(|err| Error::Port(Box::new(err)))?
		})
		.await?;
	let lease = live_lease(store, outside, auth, judge).await?;
	let run = auth.run_id.get().to_string();
	let remote = runner
		.http
		.pod(&lease)
		.file_manifest(
			outside,
			&FileManifestRequest {
				scratch_space_id: run.clone(),
				root: ".".into(),
				ignore_files: vec![],
				exclude: vec![".aidash/**".into()],
				include: vec![],
				max_files: None,
				after: None,
				missing_ok: true,
			},
		)
		.await?;
	let mut known: BTreeMap<String, (u64, String)> = remote
		.files
		.into_iter()
		.map(|f| {
			(
				f.path.trim_start_matches("./").to_owned(),
				(f.size, f.sha256),
			)
		})
		.collect();
	for (path, bytes, sha256) in local {
		let size = bytes.len() as u64;
		if known.get(&path) == Some(&(size, sha256.clone())) {
			continue;
		}
		let mut offset = 0usize;
		loop {
			let end = (offset + CHUNK_BYTES).min(bytes.len());
			let final_chunk = end == bytes.len();
			let lease = live_lease(store, outside, auth, judge).await?;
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
	known: &BTreeMap<String, (u64, String)>,
) -> Result<()> {
	let lease = live_lease(store, outside, auth, judge).await?;
	let run = auth.run_id.get().to_string();
	let remote = runner
		.http
		.pod(&lease)
		.file_manifest(
			outside,
			&FileManifestRequest {
				scratch_space_id: run.clone(),
				root: ".".into(),
				ignore_files: vec![],
				exclude: vec![".aidash/**".into()],
				include: vec![],
				max_files: None,
				after: None,
				missing_ok: true,
			},
		)
		.await?;
	for file in remote.files {
		let path = file.path.trim_start_matches("./").to_owned();
		if path.is_empty()
			|| path.starts_with(".aidash")
			|| file.size > MAX_SYNC_FILE_BYTES
			|| known.get(&path) == Some(&(file.size, file.sha256.clone()))
		{
			continue;
		}
		let mut bytes = Vec::with_capacity(file.size as usize);
		let mut offset = 0u64;
		loop {
			let lease = live_lease(store, outside, auth, judge).await?;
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
		scratch::save(store, outside, auth, &path, bytes).await?;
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
	let (known, mut result) = if recovering {
		let lease = live_lease(store, outside, auth, judge).await?;
		match runner.http.pod(&lease).result(outside, &op_id).await {
			Ok(existing) => (BTreeMap::new(), existing),
			Err(_) => {
				let known = sync_to_pod(store, outside, &runner, auth, judge).await?;
				let lease = live_lease(store, outside, auth, judge).await?;
				let started = runner
					.http
					.pod(&lease)
					.execute(
						outside,
						&CommandRequest {
							operation_id: op_id.clone(),
							scratch_space_id: run.clone(),
							run_id: run.clone(),
							code,
							expected_session_id: None,
							cwd,
							duty_thread_id: None,
							timeout_seconds: Some(timeout_seconds.unwrap_or(120).clamp(1, 300)),
							background: false,
							notify_on_exit: false,
							proxy_credential: None,
						},
					)
					.await?;
				(known, started)
			}
		}
	} else {
		let known = sync_to_pod(store, outside, &runner, auth, judge).await?;
		let lease = live_lease(store, outside, auth, judge).await?;
		let started = runner
			.http
			.pod(&lease)
			.execute(
				outside,
				&CommandRequest {
					operation_id: op_id.clone(),
					scratch_space_id: run.clone(),
					run_id: run.clone(),
					code,
					expected_session_id: None,
					cwd,
					duty_thread_id: None,
					timeout_seconds: Some(timeout_seconds.unwrap_or(120).clamp(1, 300)),
					background: false,
					notify_on_exit: false,
					proxy_credential: None,
				},
			)
			.await?;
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
	sync_from_pod(store, outside, &runner, auth, judge, &known).await?;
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
		let (run_row, lease) = self
			.store
			.transact(outside, auth.workspace_id, move |state, now| {
				let run = state.participant(auth, now)?.clone();
				if !binding::agent(state, &run)?.1.plugins.contains(&id_str) {
					return Err(denied());
				}
				let expires_at = run
					.lease_expires_at
					.filter(|end| *end > now)
					.unwrap_or_else(|| now + chrono::Duration::minutes(1));
				Ok((run, crate::registry::pod_lease_at(scope, expires_at)))
			})
			.await?;
		let loaded = binding::package(&self.store, outside, &run_row, self.plugin_id).await?;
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

async fn plugin_files(
	store: &Store,
	outside: &mut OutsideTx,
	run: &TaskRun,
	id: PluginId,
) -> Result<(LoadedPlugin, Vec<PluginFile>)> {
	let auth = run.authority();
	let by = aidash_domain::task::Actor::Run(run, &auth);
	let plugin = PluginRepository::get(store, run.workspace_id, by, id).await?;
	if plugin.id != id
		|| plugin.workspace_id != run.workspace_id
		|| !plugin.enabled
		|| plugin.saved_by.is_none()
	{
		return Err(denied());
	}
	let files = store.pinned_files(outside, by, &plugin).await?;
	let loaded = aidash_domain::agent_plugin::load(&files).map_err(aidash_domain::Error::from)?;
	if aidash_domain::agent_plugin::AgentPluginRef::of(&loaded, &plugin.package.source)
		!= plugin.package
	{
		return Err(denied());
	}
	Ok((loaded, files))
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
	run: &TaskRun,
	plugin_id: PluginId,
) -> Result<Vec<ToolSpec>> {
	let (loaded, files) = plugin_files(store, outside, run, plugin_id).await?;
	let has_stdio = loaded
		.servers
		.values()
		.any(|s| matches!(s, McpServer::Stdio(_)));
	if !has_stdio {
		return Ok(Vec::new());
	}
	let auth = run.authority();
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
	run: &TaskRun,
	invocation_id: Uuid,
	bound_name: &str,
	arguments: Value,
) -> Result<Option<Value>> {
	let auth = run.authority();
	let plugin_ids = store
		.transact(outside, auth.workspace_id, move |state, now| {
			let current = state.participant(auth, now)?;
			Ok(binding::agent(state, current)?.1.plugins.clone())
		})
		.await?;
	for raw_id in plugin_ids {
		let plugin_id: PluginId = raw_id.parse().map_err(|_| denied())?;
		let (loaded, files) = plugin_files(store, outside, run, plugin_id).await?;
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
}
