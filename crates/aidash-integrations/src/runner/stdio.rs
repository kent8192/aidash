//! A stdio host is pinned to one verified Plugin copy and one Run or trial.
use super::{PodLease, RunnerHttp, RunnerRefusal};
use aidash_application::{
	Error, OutsideTx, Result,
	ports::tools::{PluginServer, SessionScope, StdioInvocation, StdioPluginHost, StdioStart},
	task_group::{IsolatedHandle, spawn_isolated_root},
	upstream::Service,
};
use aidash_domain::{
	ForbiddenReason,
	agent_plugin::{self, LoadedPlugin, McpServer, PluginFile, stdio_session},
};
use aidash_runner_protocol::{EgressCredential, FileWriteRequest, McpCallRequest, McpStartRequest};
use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::{collections::HashMap, num::NonZeroU64, sync::Arc, time::Duration};
use tokio::sync::Mutex;
use uuid::Uuid;

#[derive(Clone, Copy)]
pub enum PluginAction<'a> {
	Check,
	Start(Uuid),
	Invoke(StdioInvocation<'a>),
	Stop(Uuid),
}

/// Resolve the live Pod and recheck Workspace access, package pin, execution
/// generation and Egress. Invoke checks the dispatch right for the exact input.
/// Only Start can receive a proxy credential. Stop needs cleanup authority.
#[async_trait]
pub trait PluginAccess: Send + Sync {
	async fn admit(
		&self,
		outside: &mut OutsideTx,
		scope: SessionScope,
		server: &PluginServer,
		action: PluginAction<'_>,
	) -> Result<(PodLease, Option<EgressCredential>)>;
}

struct Session {
	server: PluginServer,
	// An upload, process, invocation and stop all address this incarnation.
	pod: (Uuid, NonZeroU64),
	// StdioSessions serializes calls to one server. Each admission is single use.
	pending: Option<(Value, PodLease)>,
}

pub struct StdioHost {
	scope: SessionScope,
	plugin: LoadedPlugin,
	files: Vec<PluginFile>,
	runner: Arc<RunnerHttp>,
	access: Arc<dyn PluginAccess>,
	sessions: Mutex<HashMap<Uuid, Session>>,
}

fn denied() -> Error {
	Error::ForbiddenBecause(ForbiddenReason::WrongScope)
}

fn exchange_failure(error: Error) -> Error {
	if matches!(error, Error::ForbiddenBecause(_))
		|| RunnerRefusal::before_dispatch(&error).is_some()
	{
		return Error::ToolNotDelivered {
			message: "stdio request refused before dispatch".into(),
			retry_after: None,
		};
	}
	Error::upstream(Service::Plugin, "stdio exchange", "delivery unconfirmed")
}

impl StdioHost {
	pub fn new(
		scope: SessionScope,
		files: Vec<PluginFile>,
		runner: Arc<RunnerHttp>,
		access: Arc<dyn PluginAccess>,
	) -> Result<Self> {
		let plugin = agent_plugin::load(&files).map_err(aidash_domain::Error::from)?;
		Ok(Self {
			scope,
			files,
			plugin,
			runner,
			access,
			sessions: Mutex::default(),
		})
	}

	fn launch(&self, scope: SessionScope, server: &PluginServer) -> Result<stdio_session::Launch> {
		if scope != self.scope
			|| self.plugin.digest != server.digest
			|| self.plugin.manifest.name != server.plugin
		{
			return Err(denied());
		}
		let Some(McpServer::Stdio(config)) = self.plugin.servers.get(&server.server) else {
			return Err(denied());
		};
		stdio_session::launch(&server.digest, &server.plugin, scope.id(), config)
			.map_err(|reason| Error::Invalid(reason.into()))
	}

	async fn authorize(
		&self,
		outside: &mut OutsideTx,
		server: &PluginServer,
		action: PluginAction<'_>,
	) -> Result<(PodLease, Option<EgressCredential>)> {
		let (lease, credential) = self
			.access
			.admit(outside, self.scope, server, action)
			.await?;
		let changed = self.sessions.lock().await.values().any(|session| {
			&session.server == server && session.pod != (lease.pod_id, lease.pod_generation)
		});
		if lease.scope != self.scope
			|| changed
			|| credential
				.as_ref()
				.is_some_and(|c| c.0.is_empty() || !matches!(action, PluginAction::Start(_)))
		{
			return Err(denied());
		}
		Ok((lease, credential))
	}

	/// Keep a disposable Trial Pod's 30 s execution lease alive during long stdio calls.
	fn spawn_trial_renewer(
		&self,
		outside: &mut OutsideTx,
		server: &PluginServer,
	) -> Option<IsolatedHandle<()>> {
		if !matches!(self.scope, SessionScope::Trial { .. }) {
			return None;
		}
		let scope = self.scope;
		let server = server.clone();
		let runner = self.runner.clone();
		let access = self.access.clone();
		Some(spawn_isolated_root(outside, move |child| {
			Box::pin(async move {
				let mut tick = tokio::time::interval_at(
					tokio::time::Instant::now() + Duration::from_secs(10),
					Duration::from_secs(10),
				);
				tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
				loop {
					tick.tick().await;
					let Ok((fresh, _)) = access
						.admit(child, scope, &server, PluginAction::Check)
						.await
					else {
						break;
					};
					if let Err(error) = runner.pod(&fresh).renew(child).await {
						tracing::warn!(pod_id = %fresh.pod_id, %error, "trial Pod lease renewal failed");
						break;
					}
				}
			})
		}))
	}

	async fn upload(&self, outside: &mut OutsideTx, start: &StdioStart) -> Result<()> {
		let run = self.scope.id().to_string();
		for file in &self.files {
			let executable = start.launch.executable.as_ref() == Some(&file.path);
			let mut offset = 0;
			loop {
				let end = (offset + 1024 * 1024).min(file.bytes.len());
				let request = FileWriteRequest {
					scratch_space_id: run.clone(),
					run_id: run.clone(),
					path: format!("{}/{}", start.launch.plugin_root, file.path),
					data: STANDARD.encode(&file.bytes[offset..end]),
					offset: offset as u64,
					final_chunk: end == file.bytes.len(),
					mode: Some(if executable { 0o755 } else { 0o644 }),
				};
				let (lease, _) = self
					.authorize(outside, &start.server, PluginAction::Check)
					.await?;
				let written = self
					.runner
					.pod(&lease)
					.file_write(outside, &request)
					.await?;
				if written.size != end as u64 {
					return Err(Error::Conflict("incomplete Plugin upload".into()));
				}
				if request.final_chunk {
					break;
				}
				offset = end;
			}
		}
		Ok(())
	}
}

#[async_trait]
impl StdioPluginHost for StdioHost {
	async fn admit(
		&self,
		outside: &mut OutsideTx,
		scope: SessionScope,
		server: &PluginServer,
		call: Option<StdioInvocation<'_>>,
	) -> Result<()> {
		self.launch(scope, server)?;
		let (lease, _) = self
			.authorize(
				outside,
				server,
				call.map_or(PluginAction::Check, PluginAction::Invoke),
			)
			.await?;
		if let Some(call) = call {
			let mut sessions = self.sessions.lock().await;
			let session = sessions
				.values_mut()
				.find(|s| &s.server == server)
				.ok_or_else(denied)?;
			session.pending = Some((json!({"name":call.tool, "arguments":call.arguments}), lease));
		}
		Ok(())
	}

	async fn start(&self, outside: &mut OutsideTx, start: &StdioStart) -> Result<()> {
		if start.operation_id.is_nil() || self.launch(start.scope, &start.server)? != start.launch {
			return Err(denied());
		}
		let (initial, _) = self
			.authorize(outside, &start.server, PluginAction::Check)
			.await?;
		{
			let mut sessions = self.sessions.lock().await;
			if sessions.contains_key(&start.operation_id)
				|| sessions.values().any(|s| s.server == start.server)
			{
				return Err(Error::Conflict("stdio session already exists".into()));
			}
			sessions.insert(
				start.operation_id,
				Session {
					server: start.server.clone(),
					pod: (initial.pod_id, initial.pod_generation),
					pending: None,
				},
			);
		}
		self.upload(outside, start).await?;
		let (lease, proxy_credential) = self
			.authorize(
				outside,
				&start.server,
				PluginAction::Start(start.operation_id),
			)
			.await?;
		let run = self.scope.id().to_string();
		let request = McpStartRequest {
			operation_id: start.operation_id.to_string(),
			scratch_space_id: run.clone(),
			run_id: run,
			install: String::new(),
			command: start.launch.command.clone(),
			env: start.launch.env.clone(),
			plugin_data: stdio_session::in_pod(&start.launch.plugin_data),
			proxy_credential,
		};
		let renewer = self.spawn_trial_renewer(outside, &start.server);
		let reply = self.runner.pod(&lease).mcp_start(outside, &request).await;
		if let Some(handle) = renewer {
			handle.abort_and_join().await;
		}
		let reply = reply?;
		if reply.operation_id != request.operation_id {
			return Err(denied());
		}
		Ok(())
	}

	async fn exchange(
		&self,
		outside: &mut OutsideTx,
		scope: SessionScope,
		operation_id: Uuid,
		message: Value,
		timeout_seconds: u32,
	) -> Result<Value> {
		if scope != self.scope || message["jsonrpc"] != "2.0" {
			return Err(denied());
		}
		let (server, pending) = {
			let mut sessions = self.sessions.lock().await;
			let session = sessions.get_mut(&operation_id).ok_or_else(denied)?;
			(session.server.clone(), session.pending.take())
		};
		let lease = match message["method"].as_str() {
			Some("tools/call") => {
				let (params, lease) = pending.ok_or_else(denied)?;
				if params != message["params"] {
					return Err(denied());
				}
				lease
			}
			Some("initialize" | "notifications/initialized" | "tools/list") => {
				self.authorize(outside, &server, PluginAction::Check)
					.await?
					.0
			}
			_ => return Err(denied()),
		};
		let request = McpCallRequest {
			operation_id: operation_id.to_string(),
			message,
			timeout_seconds,
		};
		let renewer = (timeout_seconds > 15)
			.then(|| self.spawn_trial_renewer(outside, &server))
			.flatten();
		let reply = self
			.runner
			.pod(&lease)
			.mcp_call(outside, &request)
			.await
			.map_err(exchange_failure);
		if let Some(handle) = renewer {
			handle.abort_and_join().await;
		}
		Ok(reply?.message)
	}

	async fn stop(
		&self,
		outside: &mut OutsideTx,
		scope: SessionScope,
		operation_id: Uuid,
	) -> Result<()> {
		if scope != self.scope {
			return Err(denied());
		}
		let Some(server) = self
			.sessions
			.lock()
			.await
			.get(&operation_id)
			.map(|s| s.server.clone())
		else {
			return Ok(());
		};
		let (lease, _) = self
			.authorize(outside, &server, PluginAction::Stop(operation_id))
			.await?;
		let pod = self.runner.pod(&lease);
		let run = scope.id().to_string();
		let id = operation_id.to_string();
		if !pod.refuse_command(outside, &id, &run, &run).await?.refused {
			pod.mcp_stop(outside, &id).await?;
		}
		self.sessions.lock().await.remove(&operation_id);
		Ok(())
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn only_explicit_pre_dispatch_failures_allow_another_attempt() {
		for (status, code, delivered_unknown) in [
			(409, "mcp_busy", false),
			(400, "invalid_request", false),
			(408, "invalid_request", true),
			(500, "mcp_busy", true),
			(409, "mcp_call_failed", true),
			(409, "unknown", true),
		] {
			let error = super::super::refusal("mcp/call", status, &json!({"code":code}), None);
			let failure = exchange_failure(error);
			assert_eq!(matches!(failure, Error::Upstream(_)), delivered_unknown);
			assert_eq!(
				matches!(failure, Error::ToolNotDelivered { .. }),
				!delivered_unknown
			);
		}
	}
}
