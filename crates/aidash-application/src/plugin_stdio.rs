//! One isolated stdio MCP process per execution generation and pinned server.
//! A cancelled start or exchange leaves its operation id pending. No successor
//! can use that slot until the Runner confirms the earlier process stopped.
use crate::{
	Error, OutsideTx, Result, mcp_listing,
	ports::tools::{
		ListFailure, PluginServer, SessionScope, StdioInvocation, StdioPluginHost,
		StdioPluginSessions, StdioStart,
	},
	upstream::Service,
};
use aidash_domain::{
	ForbiddenReason,
	agent_plugin::{self, ListedTool, PluginName, ServerName, StdioServer, stdio_session},
	tool::outside::{Ended, OutsideRefusal},
};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::{
	collections::{BTreeMap, BTreeSet},
	sync::Arc,
};
use tokio::sync::{Mutex, RwLock};
use uuid::Uuid;

pub const CALL_SECONDS: u32 = 600;
const SETUP_SECONDS: u32 = 60;
const PROTOCOL_VERSION: &str = "2025-06-18";
const MAX_ERROR_MESSAGE: usize = 4096;

type SessionKey = (PluginName, String, ServerName);

#[derive(Default)]
struct Slot {
	operation: Option<Uuid>,
	live: Option<Session>,
}

struct Session {
	operation: Uuid,
	config: StdioServer,
	listed: Vec<ListedTool>,
	next_id: u64,
}

/// The host creates one group per Run generation, or one per isolated trial.
pub struct StdioSessions {
	scope: SessionScope,
	host: Arc<dyn StdioPluginHost>,
	closed: RwLock<bool>,
	slots: Mutex<BTreeMap<SessionKey, Arc<Mutex<Slot>>>>,
}

impl StdioSessions {
	pub fn bind(scope: SessionScope, host: Arc<dyn StdioPluginHost>) -> Self {
		Self {
			scope,
			host,
			closed: RwLock::new(false),
			slots: Mutex::default(),
		}
	}

	async fn open(
		&self,
		outside: &mut OutsideTx,
		run: Uuid,
		server: &PluginServer,
		config: &StdioServer,
	) -> Result<tokio::sync::OwnedMutexGuard<Slot>> {
		if run != self.scope.id() {
			return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
		}
		let key = (
			server.plugin.clone(),
			server.digest.clone(),
			server.server.clone(),
		);
		let slot = self.slots.lock().await.entry(key).or_default().clone();
		let mut slot = slot.lock_owned().await;
		self.host.admit(outside, self.scope, server, None).await?;
		if let Some(live) = &slot.live {
			if &live.config != config {
				return Err(Error::Conflict("stdio configuration changed".into()));
			}
		} else {
			self.stop(outside, &mut slot).await?;
			let launch = stdio_session::launch(&server.digest, &server.plugin, run, config)
				.map_err(|cause| Error::Invalid(cause.to_owned()))?;
			let operation = Uuid::new_v4();
			let start = StdioStart {
				scope: self.scope,
				operation_id: operation,
				server: server.clone(),
				launch,
			};
			slot.operation = Some(operation);
			let mut session = Session {
				operation,
				config: config.clone(),
				listed: Vec::new(),
				next_id: 0,
			};
			let opened = async {
				self.host.start(outside, &start).await?;
				self.handshake(outside, &mut session).await?;
				self.host.admit(outside, self.scope, server, None).await
			}
			.await;
			if let Err(error) = opened {
				if outside.is_usable() {
					let _ = self.stop(outside, &mut slot).await;
				}
				return Err(error);
			}
			slot.live = Some(session);
		}
		Ok(slot)
	}

	async fn stop(&self, outside: &mut OutsideTx, slot: &mut Slot) -> Result<()> {
		slot.live = None;
		if let Some(operation) = slot.operation {
			self.host.stop(outside, self.scope, operation).await?;
			slot.operation = None;
		}
		Ok(())
	}

	/// Refuse new work first. A repeated close retries any unconfirmed stops.
	pub async fn close(&self, outside: &mut OutsideTx) -> Result<()> {
		let mut closed = self.closed.write().await;
		*closed = true;
		let slots = self.slots.lock().await;
		let mut failure = None;
		for slot in slots.values() {
			let mut slot = slot.lock().await;
			if let Err(error) = self.stop(outside, &mut slot).await {
				failure.get_or_insert(error);
			}
		}
		failure.map_or(Ok(()), Err)
	}

	async fn exchange(
		&self,
		outside: &mut OutsideTx,
		session: &mut Session,
		method: &str,
		params: Value,
		seconds: u32,
	) -> Result<Value> {
		session.next_id += 1;
		let id = session.next_id;
		let message = json!({"jsonrpc":"2.0","method":method,"id":id,"params":params});
		let answer = self
			.host
			.exchange(outside, self.scope, session.operation, message, seconds)
			.await?;
		if answer["id"].as_u64() != Some(id)
			|| answer["jsonrpc"] != "2.0"
			|| answer.get("error").is_some() == answer.get("result").is_some()
		{
			return Err(Error::upstream(
				Service::Plugin,
				"read MCP response",
				"invalid MCP response",
			));
		}
		Ok(answer)
	}

	async fn handshake(&self, outside: &mut OutsideTx, session: &mut Session) -> Result<()> {
		let answer = self
			.exchange(
				outside,
				session,
				"initialize",
				json!({
					"protocolVersion":PROTOCOL_VERSION,"capabilities":{},
					"clientInfo":{"name":"aidash","version":env!("CARGO_PKG_VERSION")},
				}),
				SETUP_SECONDS,
			)
			.await?;
		if !answer["result"].is_object() {
			return Err(ListFailure::InitializeFailed.into());
		}
		self.host
			.exchange(
				outside,
				self.scope,
				session.operation,
				json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
				SETUP_SECONDS,
			)
			.await?;
		outside
			.deadline(mcp_listing::MCP_LIST_TIMEOUT)
			.run(async {
				let mut cursor = None;
				let mut names = BTreeSet::new();
				let mut remaining =
					mcp_listing::Remaining::new(mcp_listing::MAX_LISTED_SCHEMA_BYTES);
				loop {
					let params = cursor
						.map_or_else(|| json!({}), |cursor: String| json!({"cursor": cursor}));
					let mut answer = self
						.exchange(
							outside,
							session,
							"tools/list",
							params,
							mcp_listing::MCP_LIST_TIMEOUT.as_secs() as u32,
						)
						.await?;
					let page: mcp_listing::Page<Value> =
						serde_json::from_value(answer["result"].take())
							.map_err(|_| ListFailure::InvalidResponse)?;
					remaining.account(&page)?;
					for tool in page.tools {
						let name = tool["name"].as_str().ok_or(ListFailure::InvalidResponse)?;
						if !names.insert(name.to_owned()) {
							return Err(ListFailure::InvalidResponse.into());
						}
						session.listed.push(ListedTool {
							name: name.to_owned(),
							description: tool["description"].as_str().map(str::to_owned),
							input_schema: tool["inputSchema"].clone(),
						});
					}
					cursor = page.next_cursor;
					if cursor.is_none() {
						return Ok::<_, Error>(());
					}
				}
			})
			.await
			.map_err(|_| ListFailure::ListingTimeout)?
	}
}

#[async_trait]
impl StdioPluginSessions for StdioSessions {
	async fn close(&self, outside: &mut crate::OutsideTx) -> crate::Result<()> {
		StdioSessions::close(self, outside).await
	}
	async fn list(
		&self,
		outside: &mut OutsideTx,
		run: Uuid,
		server: &PluginServer,
		config: &StdioServer,
	) -> Result<Vec<ListedTool>> {
		let closed = self.closed.read().await;
		if *closed {
			return Err(Error::ForbiddenBecause(ForbiddenReason::AuthorityChanged));
		}
		let slot = self.open(outside, run, server, config).await?;
		Ok(slot
			.live
			.as_ref()
			.expect("handshake succeeded")
			.listed
			.clone())
	}

	async fn call(
		&self,
		outside: &mut OutsideTx,
		run: Uuid,
		server: &PluginServer,
		config: &StdioServer,
		tool: &str,
		schema_digest: &str,
		replay_safe: bool,
		arguments: Value,
		key: &str,
	) -> Result<Value> {
		let closed = self.closed.read().await;
		if *closed {
			return Err(Error::ForbiddenBecause(ForbiddenReason::AuthorityChanged));
		}
		if !arguments.is_object() {
			return Err(OutsideRefusal::ArgumentsNotObject.error().into());
		}
		let mut slot =
			self.open(outside, run, server, config)
				.await
				.map_err(|_| Error::ToolNotDelivered {
					message: "stdio session unavailable".into(),
					retry_after: None,
				})?;
		let session = slot.live.as_ref().expect("handshake succeeded");
		if !session.listed.iter().any(|listed| {
			listed.name == tool
				&& agent_plugin::schema_digest(&listed.input_schema) == schema_digest
		}) {
			return Err(OutsideRefusal::CapabilityChanged {
				tool: tool.to_owned(),
			}
			.error()
			.into());
		}
		// Both a warm session lock and a cold handshake can outlive admission.
		self.host
			.admit(
				outside,
				self.scope,
				server,
				Some(StdioInvocation {
					tool,
					schema_digest,
					arguments: &arguments,
					operation_key: key,
				}),
			)
			.await?;
		let mut session = slot.live.take().expect("handshake succeeded");
		let answer = self
			.exchange(
				outside,
				&mut session,
				"tools/call",
				json!({
					"name":tool,"arguments":arguments,
				}),
				CALL_SECONDS,
			)
			.await?;
		self.host
			.admit(outside, self.scope, server, None)
			.await
			.map_err(|_| {
				Error::upstream(
					Service::Plugin,
					"call tool",
					"stdio authority unconfirmed after send",
				)
			})?;
		let outcome = call_result(answer, replay_safe)?;
		slot.live = Some(session);
		Ok(outcome)
	}
}

/// A JSON-RPC answer to `tools/call` as [`PluginSessions`](crate::ports::tools::PluginSessions)
/// returns it.
fn call_result(message: Value, replay_safe: bool) -> Result<Value> {
	if let Some(result) = message.get("result")
		&& result.get("content").is_some_and(Value::is_array)
		&& result.get("isError").is_none_or(Value::is_boolean)
	{
		if result.get("isError") == Some(&Value::Bool(true)) {
			return Ok(json!({"is_error": true, "content": result["content"]}));
		}
		// The server's own object goes under its own key, so nothing in it reads as
		// Aidash's report of a failure (#2199).
		return Ok(aidash_domain::agent_result::outside_body(result.clone()));
	}
	if let Some(error) = message.get("error") {
		let text = error
			.get("message")
			.and_then(Value::as_str)
			.unwrap_or("MCP error");
		let end = text
			.char_indices()
			.map(|(index, c)| index + c.len_utf8())
			.take_while(|end| *end <= MAX_ERROR_MESSAGE)
			.last()
			.unwrap_or(0);
		let words = text[..end].to_owned();
		let receipt = json!({"error": {"kind": "mcp_error", "message": words}});
		let code = error.get("code").and_then(Value::as_i64);
		let ended = Ended::protocol_error(code, replay_safe);
		return Ok(OutsideRefusal::ProtocolError { words }.mark(ended, receipt));
	}
	// The server answered something that is not a response; whether the call ran is unknown.
	Err(Error::upstream(
		Service::Plugin,
		"read tool answer",
		"MCP answer was unreadable",
	))
}

#[cfg(test)]
mod tests;
