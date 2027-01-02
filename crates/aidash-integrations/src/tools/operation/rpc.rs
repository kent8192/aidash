//! A session belongs to exactly one dispatch. The setup RPCs may fail without
//! sending tools/call. Once sent, a broken session never reinitializes it.
use super::{Attempt, Observation, TransportReport, Value, Wire, failed, json, report};
use aidash_application::{
	mcp_listing::{self, MAX_LISTED_SCHEMA_BYTES},
	ports::tools::ListFailure,
};
use aidash_domain::agent_plugin::schema_digest;
use futures_util::StreamExt;
use reqwest::{RequestBuilder, Response, header::CONTENT_TYPE};
use rmcp::model::{CallToolResult, InitializeResult};
use sse_stream::SseStream;
use uuid::Uuid;

const LIMIT: usize = 256_000;

impl Wire<'_> {
	async fn message(&self, mut response: Response, id: &str, limit: usize) -> Attempt<Value> {
		let valid = |message: &Value| {
			message["jsonrpc"] == "2.0"
				&& message["id"] == id
				&& message.get("method").is_none()
				&& (message.get("result").is_some() ^ message.get("error").is_some())
		};
		let media = response
			.headers()
			.get(CONTENT_TYPE)
			.and_then(|header| header.to_str().ok())
			.and_then(|value| value.split(';').next())
			.unwrap_or_default()
			.trim();
		if media.eq_ignore_ascii_case("application/json") {
			let bytes = self.body(response, limit).await?;
			return serde_json::from_slice(&bytes)
				.ok()
				.filter(valid)
				.ok_or(Observation::LostResponse);
		}
		if !media.eq_ignore_ascii_case("text/event-stream") {
			return Err(Observation::LostResponse);
		}
		// Bound the whole stream, including unterminated fields and progress.
		let chunks = async_stream::stream! {
			let mut left = limit;
			while let Ok(Some(chunk)) = self.chunk(&mut response).await {
				let Some(remaining) = left.checked_sub(chunk.len()) else { break };
				left = remaining;
				if !chunk.is_empty() {
					yield Ok::<_,std::io::Error>(chunk);
				}
			}
		};
		let mut events = std::pin::pin!(SseStream::from_bytes_stream(chunks));
		while let Some(Ok(event)) = events.next().await {
			if matches!(event.event.as_deref(), None | Some("message"))
				&& let Some(data) = event.data
				&& let Ok(message) = serde_json::from_str(&data)
				&& valid(&message)
			{
				return Ok(message);
			}
		}
		Err(Observation::LostResponse)
	}

	async fn setup(&self, name: &str, digest: &str) -> Option<RequestBuilder> {
		let mut request = self
			.request
			.try_clone()?
			.header("accept", "application/json, text/event-stream");
		let id = Uuid::new_v4().to_string();
		let init = json!({"jsonrpc":"2.0","id":id,"method":"initialize","params":{
			"protocolVersion":"2025-11-25", "capabilities":{},
			"clientInfo":{"name":"aidash","version":env!("CARGO_PKG_VERSION")}
		}});
		let response = self.post(request.try_clone()?, init).await.ok()?;
		if !response.status().is_success() {
			return None;
		}
		if let Some(session) = response.headers().get("mcp-session-id") {
			request = request.header("mcp-session-id", session.clone());
		}
		let mut reply = self.message(response, &id, LIMIT).await.ok()?;
		let init: InitializeResult = serde_json::from_value(reply["result"].take()).ok()?;
		let version = init.protocol_version.to_string();
		if init.capabilities.tools.is_none()
			|| !matches!(version.as_str(), "2025-11-25" | "2025-06-18" | "2025-03-26")
		{
			return None;
		}
		request = request.header("mcp-protocol-version", version);
		let notify = json!({"jsonrpc":"2.0","method":"notifications/initialized"});
		let response = self.post(request.try_clone()?, notify).await.ok()?;
		if !response.status().is_success() {
			return None;
		}
		drop(response);
		let tools = mcp_listing::list::<Value, ListFailure, _>(|cursor| {
			let request = request.try_clone();
			async move {
				let id = Uuid::new_v4().to_string();
				let params = cursor.map_or_else(|| json!({}), |cursor| json!({"cursor":cursor}));
				let payload =
					json!({"jsonrpc":"2.0","id":id,"method":"tools/list","params":params});
				let response = self
					.post(request.ok_or(ListFailure::InvalidResponse)?, payload)
					.await
					.map_err(|_| ListFailure::InvalidResponse)?;
				if !response.status().is_success() {
					return Err(ListFailure::InvalidResponse);
				}
				let mut page = self
					.message(response, &id, MAX_LISTED_SCHEMA_BYTES + LIMIT)
					.await
					.map_err(|_| ListFailure::InvalidResponse)?;
				serde_json::from_value(page["result"].take())
					.map_err(|_| ListFailure::InvalidResponse)
			}
		})
		.await
		.ok()?;
		let mut listed = tools.iter().filter(|tool| tool["name"] == name);
		let schema = &listed.next()?["inputSchema"];
		(listed.next().is_none() && schema.is_object() && schema_digest(schema) == digest)
			.then_some(request)
	}

	pub(super) async fn mcp(
		&self,
		name: &str,
		digest: &str,
		key: Option<&str>,
		arguments: Value,
		status: &mut u16,
	) -> TransportReport {
		// An idempotency argument is part of the approved payload. Injecting
		// it here would change the digest after consent.
		if !arguments.is_object()
			|| key.is_some_and(|key| {
				arguments[key]
					.as_str()
					.is_none_or(|value| value.trim().is_empty())
			}) {
			return failed(Observation::BeforeSend);
		}
		let Some(request) = self.setup(name, digest).await else {
			return failed(Observation::McpSetupFailure);
		};
		let id = Uuid::new_v4().to_string();
		let payload = json!({"jsonrpc":"2.0","id":id,"method":"tools/call",
            "params":{"name":name,"arguments":arguments}});
		let response = match self.post(request, payload).await {
			Ok(response) => response,
			Err(error) => return failed(error),
		};
		*status = response.status().as_u16();
		if !response.status().is_success() {
			return self
				.status(response, Observation::McpHttpFailure(*status))
				.await;
		}
		let Ok(mut message) = self.message(response, &id, LIMIT).await else {
			return failed(Observation::LostResponse);
		};
		if let Some(error) = message.get("error")
			&& let Some(code) = error["code"].as_i64()
			&& let Some(words) = error["message"].as_str()
		{
			let observation = Observation::McpRpcError(code);
			if matches!(code, -32601 | -32602) {
				return report(
					observation,
					super::super::mcp_protocol_failure(code as i32, words, false),
				);
			}
			return failed(observation);
		}
		if message["result"]["content"].is_array()
			&& message["result"]
				.get("resultType")
				.is_none_or(|kind| kind == "complete")
			&& message["result"]
				.get("isError")
				.is_none_or(Value::is_boolean)
			&& let Ok(result) = serde_json::from_value::<CallToolResult>(message["result"].take())
		{
			let is_error = result.is_error.unwrap_or(false);
			if let Ok(output) = super::super::mcp::result_value(result) {
				return report(Observation::McpResult { is_error }, output);
			}
		}
		failed(Observation::LostResponse)
	}
}
