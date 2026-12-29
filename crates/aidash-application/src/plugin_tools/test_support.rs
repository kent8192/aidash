//! In-process MCP adapter for tests of the Workspace execution path.
use crate::{Error, Result};
use aidash_domain::ForbiddenReason;
use async_trait::async_trait;
use serde_json::json;

pub fn listed_tool(name: &str) -> aidash_domain::agent_plugin::ListedTool {
	aidash_domain::agent_plugin::ListedTool {
		name: name.into(),
		description: Some(format!("Does {name}.")),
		input_schema: json!({
			"type": "object",
			"properties": {"q": {"type": "string"}},
			"required": ["q"],
			"additionalProperties": false,
		}),
	}
}

/// What a scripted server does when listed.
pub enum Listed {
	Connection(aidash_domain::agent_plugin::ConnectionCause),
	Tools(Vec<aidash_domain::agent_plugin::ListedTool>),
	Forbidden,
	Failed(crate::ports::tools::ListFailure),
	Invalid,
	/// An error whose text carries what a finding must never show.
	Leaky(String),
	SecretUnavailable,
	/// The server refused the pasted secret the listing carried.
	SecretRejected,
	Hang,
}

/// One `tools/call` as the fake sessions saw it.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionCall {
	pub run: uuid::Uuid,
	pub server: crate::ports::tools::PluginServer,
	pub url: String,
	pub tool: String,
	pub schema_digest: String,
	pub arguments: serde_json::Value,
	pub key: String,
}

/// Sessions with scripted servers. A server nobody scripted refuses its destination.
#[derive(Default)]
pub struct FakeSessions {
	stdio: Option<std::sync::Arc<dyn crate::ports::tools::StdioPluginSessions>>,
	servers: std::sync::Mutex<
		std::collections::BTreeMap<String, (std::time::Duration, std::sync::Arc<Listed>)>,
	>,
	listings: std::sync::Mutex<Vec<(uuid::Uuid, crate::ports::tools::PluginServer)>>,
	calls: std::sync::Mutex<Vec<SessionCall>>,
	closed: std::sync::Mutex<Vec<uuid::Uuid>>,
	replies: std::sync::Mutex<std::collections::VecDeque<Result<serde_json::Value>>>,
	in_flight: std::sync::atomic::AtomicUsize,
	peak: std::sync::atomic::AtomicUsize,
}
impl FakeSessions {
	pub fn with_stdio(
		mut self,
		stdio: std::sync::Arc<dyn crate::ports::tools::StdioPluginSessions>,
	) -> Self {
		self.stdio = Some(stdio);
		self
	}

	pub fn script(&self, server: &str, listed: Listed) -> &Self {
		self.script_after(server, std::time::Duration::ZERO, listed)
	}
	pub fn script_after(&self, server: &str, delay: std::time::Duration, listed: Listed) -> &Self {
		self.servers
			.lock()
			.unwrap()
			.insert(server.into(), (delay, std::sync::Arc::new(listed)));
		self
	}
	/// The answer of the next `call`; without one, a call answers `{"content":[]}`.
	pub fn reply(&self, reply: Result<serde_json::Value>) {
		self.replies.lock().unwrap().push_back(reply);
	}
	pub fn listings(&self) -> Vec<(uuid::Uuid, crate::ports::tools::PluginServer)> {
		self.listings.lock().unwrap().clone()
	}
	pub fn calls(&self) -> Vec<SessionCall> {
		self.calls.lock().unwrap().clone()
	}
	/// The Runs whose sessions were ended, in order.
	pub fn closed(&self) -> Vec<uuid::Uuid> {
		self.closed.lock().unwrap().clone()
	}
	/// The most listings that ran at the same time.
	pub fn peak(&self) -> usize {
		self.peak.load(std::sync::atomic::Ordering::SeqCst)
	}
}
#[async_trait]
impl crate::ports::tools::PluginSessions for FakeSessions {
	async fn list(
		&self,
		_outside: &mut crate::OutsideTx,
		run: uuid::Uuid,
		server: &crate::ports::tools::PluginServer,
		_: &aidash_domain::agent_plugin::RemoteServer,
		_auth: Option<&crate::workspace_secrets::CallSecret>,
	) -> Result<Vec<aidash_domain::agent_plugin::ListedTool>> {
		use std::sync::atomic::Ordering::SeqCst;
		self.listings.lock().unwrap().push((run, server.clone()));
		let now = self.in_flight.fetch_add(1, SeqCst) + 1;
		self.peak.fetch_max(now, SeqCst);
		let scripted = self
			.servers
			.lock()
			.unwrap()
			.get(server.server.as_str())
			.cloned();
		let result = match scripted {
			None => Err(Error::ForbiddenBecause(ForbiddenReason::NotGranted)),
			Some((delay, listed)) => {
				tokio::time::sleep(delay).await;
				match &*listed {
					Listed::Tools(tools) => Ok(tools.clone()),
					Listed::Forbidden => Err(Error::ForbiddenBecause(ForbiddenReason::NotGranted)),
					Listed::Failed(failure) => Err((*failure).into()),
					Listed::Invalid => Err(Error::Invalid("not a tool list".into())),
					Listed::Connection(cause) => Err(Error::Connection(cause.clone())),
					Listed::Leaky(text) => Err(Error::upstream(
						crate::upstream::Service::Mcp,
						"list tools",
						text.clone(),
					)),
					Listed::SecretUnavailable => Err(Error::Invalid(
						aidash_domain::workspace_secrets::UNAVAILABLE.into(),
					)),
					Listed::SecretRejected => {
						Err(aidash_domain::tool::outside::OutsideRefusal::SecretRejected
							.error()
							.into())
					}
					Listed::Hang => std::future::pending().await,
				}
			}
		};
		self.in_flight.fetch_sub(1, SeqCst);
		result
	}
	async fn call(
		&self,
		_outside: &mut crate::OutsideTx,
		run: uuid::Uuid,
		server: &crate::ports::tools::PluginServer,
		config: &aidash_domain::agent_plugin::RemoteServer,
		tool: &str,
		schema_digest: &str,
		_replay_safe: bool,
		arguments: serde_json::Value,
		key: &str,
		_auth: Option<&crate::workspace_secrets::CallSecret>,
	) -> Result<serde_json::Value> {
		self.calls.lock().unwrap().push(SessionCall {
			run,
			server: server.clone(),
			url: config.url.to_string(),
			tool: tool.into(),
			schema_digest: schema_digest.into(),
			arguments,
			key: key.into(),
		});
		self.replies
			.lock()
			.unwrap()
			.pop_front()
			.unwrap_or_else(|| Ok(json!({"content": []})))
	}
	async fn close(&self, _outside: &mut crate::OutsideTx, run: uuid::Uuid) {
		self.closed.lock().unwrap().push(run);
	}
	fn stdio(&self) -> Option<std::sync::Arc<dyn crate::ports::tools::StdioPluginSessions>> {
		self.stdio.clone()
	}
}
