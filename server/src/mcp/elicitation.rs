//! Cross-replica MCP `elicitation/create` state coordination over `McpProtocolSessions.state_json`.

use crate::{
	Result, Store,
	database::{
		lock_order::{self, SortedIds},
		scope::DatabaseScope::Global,
	},
	models::McpProtocolSessions,
};
use aidash_application::OutsideTx;
use chrono::{Duration, Utc};
use reinhardt::db::orm::Model;
use serde_json::{Value, json};
use uuid::Uuid;

const MAX_RECORDED_PROMPTS: usize = 200;

/// Pending prompt kind eligible for `elicitation/create` and proxy decision tools.
#[derive(Clone, Debug)]
pub enum ElicitPrompt {
	ExactCallConsent {
		consent_id: aidash_domain::ids::ConsentId,
		call: aidash_domain::ExactCall,
		notice: String,
	},
	RunQuestion {
		question_message_id: aidash_domain::ids::MessageId,
		task_id: aidash_domain::TaskId,
		notice: String,
	},
	JudgeQuestion {
		candidate_id: aidash_domain::ids::CandidateId,
		task_id: aidash_domain::TaskId,
		notice: String,
	},
}

impl ElicitPrompt {
	pub fn key(&self) -> String {
		match self {
			Self::ExactCallConsent { consent_id, .. } => format!("consent:{consent_id}"),
			Self::RunQuestion {
				question_message_id,
				..
			} => format!("run_question:{question_message_id}"),
			Self::JudgeQuestion { candidate_id, .. } => format!("judge_question:{candidate_id}"),
		}
	}

	/// Build the JSON-RPC `elicitation/create` request payload sent to the client over SSE.
	pub fn request_json(&self, rpc_id: &str) -> Value {
		let (message, requested_schema) = match self {
			Self::ExactCallConsent { notice, .. } => (
				notice.clone(),
				json!({
					"type": "object",
					"properties": {
						"approve": {
							"type": "boolean",
							"title": "Approve exact call",
							"description": "True to approve this exact call, false to deny."
						}
					},
					"required": ["approve"]
				}),
			),
			Self::RunQuestion { notice, .. } => (
				notice.clone(),
				json!({
					"type": "object",
					"properties": {
						"answer": {
							"type": "string",
							"title": "Answer",
							"description": "Your answer to the Agent's question."
						}
					},
					"required": ["answer"]
				}),
			),
			Self::JudgeQuestion { notice, .. } => (
				notice.clone(),
				json!({
					"type": "object",
					"properties": {
						"kind": {
							"type": "string",
							"title": "Answer kind",
							"enum": ["information", "preference"],
							"description": "Whether this answer supplies factual information or a preference."
						},
						"answer": {
							"type": "string",
							"title": "Answer",
							"description": "Your answer to the Goal judge's question."
						}
					},
					"required": ["kind", "answer"]
				}),
			),
		};
		json!({
			"jsonrpc": "2.0",
			"id": rpc_id,
			"method": "elicitation/create",
			"params": {
				"message": message,
				"requestedSchema": requested_schema,
			}
		})
	}
}

/// Ensure the `state_json` root is an object with `elicitations` and `elicited_prompts`.
fn ensure_state_object(state: &mut Value) -> &mut serde_json::Map<String, Value> {
	if !state.is_object() {
		*state = json!({});
	}
	let map = state.as_object_mut().expect("object");
	if !map.get("elicitations").is_some_and(Value::is_object) {
		map.insert("elicitations".into(), json!({}));
	}
	if !map.get("elicited_prompts").is_some_and(Value::is_array) {
		map.insert("elicited_prompts".into(), json!([]));
	}
	map
}

/// Check if a prompt key has already been elicited in this protocol session.
pub async fn already_elicited(
	store: &Store,
	outside: &mut OutsideTx,
	protocol_session_id: Uuid,
	prompt_key: &str,
) -> Result<bool> {
	let row = store
		.pool
		.atomic_with(outside, &Global, async |tx| {
			Ok(McpProtocolSessions::objects()
				.filter(McpProtocolSessions::field_id().eq(protocol_session_id))
				.all_with_executor(tx)
				.await?
				.pop())
		})
		.await?;
	Ok(row.is_some_and(|r| {
		r.state_json["elicited_prompts"]
			.as_array()
			.is_some_and(|arr| arr.iter().any(|v| v.as_str() == Some(prompt_key)))
	}))
}

/// Register a pending `elicitation/create` entry in `McpProtocolSessions.state_json` before emitting the SSE frame.
pub async fn register_pending(
	store: &Store,
	outside: &mut OutsideTx,
	protocol_session_id: Uuid,
	client_session_id: Uuid,
	rpc_id: &str,
	prompt_key: &str,
) -> Result<bool> {
	let rpc_id = rpc_id.to_owned();
	let prompt_key = prompt_key.to_owned();
	store
		.pool
		.atomic_with(outside, &Global, async |tx| {
			lock_order::lock_rows::<lock_order::McpProtocolSessions, lock_order::Update>(
				tx,
				SortedIds::new([protocol_session_id]),
			)
			.await?;
			let Some(mut row) = McpProtocolSessions::objects()
				.filter(McpProtocolSessions::field_id().eq(protocol_session_id))
				.all_with_executor(tx)
				.await?
				.pop()
			else {
				return Ok(false);
			};
			let now = Utc::now();
			if row.client_session_id != client_session_id || row.expires_at <= now {
				return Ok(false);
			}
			let map = ensure_state_object(&mut row.state_json);
			map.get_mut("elicitations")
				.and_then(Value::as_object_mut)
				.expect("elicitations object")
				.insert(
					rpc_id,
					json!({
						"prompt_key": prompt_key,
						"created_at": now,
						"response": Value::Null,
					}),
				);
			row.updated_at = now;
			row.expires_at = now + Duration::hours(24);
			row.put(tx).await?;
			Ok(true)
		})
		.await
}

/// Store a client's JSON-RPC response for a pending `elicitation/create` request (cross-replica safe).
pub async fn record_client_response(
	store: &Store,
	outside: &mut OutsideTx,
	protocol_session_id: Uuid,
	client_session_id: Uuid,
	rpc_id: &str,
	response_envelope: Value,
) -> Result<bool> {
	let rpc_id = rpc_id.to_owned();
	store
		.pool
		.atomic_with(outside, &Global, async |tx| {
			lock_order::lock_rows::<lock_order::McpProtocolSessions, lock_order::Update>(
				tx,
				SortedIds::new([protocol_session_id]),
			)
			.await?;
			let Some(mut row) = McpProtocolSessions::objects()
				.filter(McpProtocolSessions::field_id().eq(protocol_session_id))
				.all_with_executor(tx)
				.await?
				.pop()
			else {
				return Ok(false);
			};
			let now = Utc::now();
			if row.client_session_id != client_session_id || row.expires_at <= now {
				return Ok(false);
			}
			let map = ensure_state_object(&mut row.state_json);
			let matched = if let Some(entry) = map
				.get_mut("elicitations")
				.and_then(Value::as_object_mut)
				.and_then(|entries| entries.get_mut(&rpc_id))
				.and_then(Value::as_object_mut)
			{
				entry.insert("response".into(), response_envelope);
				entry.insert("responded_at".into(), json!(now));
				true
			} else {
				false
			};
			row.updated_at = now;
			row.expires_at = now + Duration::hours(24);
			row.put(tx).await?;
			Ok(matched)
		})
		.await
}

/// Poll for a recorded response to `rpc_id`. Returns `Ok(Some(response))` once answered.
pub async fn poll_response(
	store: &Store,
	outside: &mut OutsideTx,
	protocol_session_id: Uuid,
	rpc_id: &str,
) -> Result<Option<Value>> {
	let row = store
		.pool
		.atomic_with(outside, &Global, async |tx| {
			Ok(McpProtocolSessions::objects()
				.filter(McpProtocolSessions::field_id().eq(protocol_session_id))
				.all_with_executor(tx)
				.await?
				.pop())
		})
		.await?;
	let Some(row) = row else {
		return Ok(None);
	};
	let response = row
		.state_json
		.get("elicitations")
		.and_then(|e| e.get(rpc_id))
		.and_then(|entry| entry.get("response"))
		.filter(|v| !v.is_null())
		.cloned();
	Ok(response)
}

/// Clean up a finished/timed-out elicitation and mark `prompt_key` as elicited so it is not re-sent repeatedly.
pub async fn finish_elicitation(
	store: &Store,
	outside: &mut OutsideTx,
	protocol_session_id: Uuid,
	client_session_id: Uuid,
	rpc_id: &str,
	prompt_key: &str,
) -> Result<()> {
	let rpc_id = rpc_id.to_owned();
	let prompt_key = prompt_key.to_owned();
	store
		.pool
		.atomic_with(outside, &Global, async |tx| {
			lock_order::lock_rows::<lock_order::McpProtocolSessions, lock_order::Update>(
				tx,
				SortedIds::new([protocol_session_id]),
			)
			.await?;
			let Some(mut row) = McpProtocolSessions::objects()
				.filter(McpProtocolSessions::field_id().eq(protocol_session_id))
				.all_with_executor(tx)
				.await?
				.pop()
			else {
				return Ok(());
			};
			let now = Utc::now();
			if row.client_session_id != client_session_id {
				return Ok(());
			}
			let map = ensure_state_object(&mut row.state_json);
			if let Some(elicitations) = map.get_mut("elicitations").and_then(Value::as_object_mut) {
				elicitations.remove(&rpc_id);
			}
			if let Some(recorded) = map
				.get_mut("elicited_prompts")
				.and_then(Value::as_array_mut)
			{
				if !recorded.iter().any(|v| v.as_str() == Some(&prompt_key)) {
					recorded.push(Value::String(prompt_key));
				}
				if recorded.len() > MAX_RECORDED_PROMPTS {
					let drop_count = recorded.len() - MAX_RECORDED_PROMPTS;
					recorded.drain(0..drop_count);
				}
			}
			row.updated_at = now;
			row.expires_at = now + Duration::hours(24);
			row.put(tx).await?;
			Ok(())
		})
		.await
}

/// Convert a JSON-RPC `id` value to its string map key.
pub fn rpc_id_key(id: &Value) -> Option<String> {
	match id {
		Value::String(s) => Some(s.clone()),
		Value::Number(n) => Some(n.to_string()),
		_ => None,
	}
}
