//! Comprehensive unit and PostgreSQL integration tests for `/mcp` (ADR 0297).

use super::{
	instructions::{INSTRUCTIONS, MAX_INSTRUCTIONS_LEN, approval_notice, question_notice},
	respond,
	tools::{
		MAX_OUTPUT_BYTES, MAX_UPLOAD_BYTES, fit_json_within_limit, paginate_items,
		slice_bytes_response, tool_definitions,
	},
};
use crate::{
	Store,
	database::{scope::DatabaseScope::Global, test_root},
	http::{Request, ResponseBody},
	models::{Identities, McpClientSessions, McpProtocolSessions},
	testing::{connect, hire, in_tenant, workspace},
};
use aidash_application::{
	OutsideTx,
	external_operations::Action,
	ports::WorkspaceRepository,
	tenants::{NewWorkspace, TenantSettings},
};
use aidash_domain::{
	ArtifactVersionRef, BoardEntryKind, ExactCall, McpAnswerSource, RunAuthority, TaskId, TenantId,
	WorkspaceAccessMode,
	candidate::Submission,
	consent::CallEffect,
	external_operations::Payload,
	ids::{ConnectionId, IdentityId},
	judgment::Verdict,
	message::NewMessage,
	task::{Leave, WaitReason},
};
use bytes::Bytes;
use chrono::{Duration, Utc};
use http::{HeaderMap, HeaderValue, StatusCode};
use http_body_util::BodyExt;
use reinhardt::db::orm::Model;
use secrecy::SecretString;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use tokio::sync::Mutex;
use uuid::Uuid;

const TEST_ORIGIN: &str = "https://aidash.example.test";
const TEST_CLIENT_ID: &str = "https://mcp-client.example.test/metadata.json";
const TEST_CLIENT_NAME: &str = "Test Editor MCP";

static ENV_LOCK: Mutex<()> = Mutex::const_new(());

async fn configure_oidc(store: &mut Store, outside: &mut OutsideTx) {
	// Configure OIDC settings so `public_origin(&store)` resolves deterministically.
	let _guard = ENV_LOCK.lock().await;
	// SAFETY: Serialized across tests via `ENV_LOCK`; only configures test OIDC origin.
	unsafe {
		std::env::set_var("AIDASH_OIDC_CLIENT_ID", "mcp-test-client");
		std::env::set_var("AIDASH_OIDC_CLIENT_SECRET", "mcp-test-secret");
		std::env::set_var("AIDASH_OIDC_PUBLIC_ORIGIN", TEST_ORIGIN);
		std::env::set_var("AIDASH_OIDC_ISSUER", "https://accounts.google.com");
		std::env::set_var("AIDASH_PROVIDER_STORE_MASTER_KEY", "11".repeat(32));
	}
	crate::identity::configure(store, outside).await.unwrap();
}

/// Insert an active `McpClientSessions` row for `person` and return its raw Bearer access token.
async fn issue_mcp_token(
	store: &Store,
	outside: &mut OutsideTx,
	person: IdentityId,
	selected_tenants: Vec<TenantId>,
) -> (Uuid, String) {
	let raw_token = format!("aidash_mcp_test_{}", Uuid::new_v4().simple());
	let token_hash =
		aidash_application::tenants::token_hash(&SecretString::from(raw_token.clone()));
	let session_id = Uuid::new_v4();
	let now = Utc::now();
	store
		.pool
		.atomic_with(outside, &Global, async |tx| {
			let identity = Identities::objects()
				.filter(Identities::field_id().eq(person.get()))
				.all_with_executor(tx)
				.await?
				.pop()
				.expect("identity exists");
			let row = McpClientSessions {
				id: session_id,
				client_id: TEST_CLIENT_ID.into(),
				client_name: TEST_CLIENT_NAME.into(),
				redirect_uri: "http://127.0.0.1:43210/callback".into(),
				state: None,
				code_challenge: "challenge".into(),
				origin: TEST_ORIGIN.into(),
				browser_exchange_id: None,
				code_hash: None,
				consumed_at: Some(now),
				identity_id: Some(person.get()),
				issuer: Some(identity.issuer),
				auth_time: Some(now),
				provider_session: None,
				selected_tenants: json!(selected_tenants),
				access_token_hash: Some(token_hash.to_vec()),
				access_expires_at: Some(now + Duration::minutes(15)),
				refresh_token_hash: None,
				previous_refresh_hash: None,
				successor_issued_at: None,
				successor_used_at: None,
				idle_seconds: 86_400,
				created_at: now,
				expires_at: now + Duration::days(30),
				last_used_at: Some(now),
				revoked_at: None,
			};
			row.add(tx).await?;
			Ok(())
		})
		.await
		.unwrap();
	(session_id, raw_token)
}

fn mcp_request(
	method: &str,
	token: Option<&str>,
	session_id: Option<&str>,
	accept: Option<&str>,
	body: Option<Value>,
) -> Request {
	let mut headers = HeaderMap::new();
	if let Some(tok) = token {
		headers.insert(
			http::header::AUTHORIZATION,
			HeaderValue::from_str(&format!("Bearer {tok}")).unwrap(),
		);
	}
	if let Some(sid) = session_id {
		headers.insert("mcp-session-id", HeaderValue::from_str(sid).unwrap());
	}
	if let Some(acc) = accept {
		headers.insert(http::header::ACCEPT, HeaderValue::from_str(acc).unwrap());
	}
	Request {
		method: method.into(),
		path: "/mcp".into(),
		headers,
		body: body
			.map(|v| Bytes::from(serde_json::to_vec(&v).unwrap()))
			.unwrap_or_default(),
		query: Default::default(),
	}
}

async fn read_body_bytes(response: ResponseBody) -> (StatusCode, HeaderMap, Bytes) {
	let status = response.status();
	let headers = response.headers().clone();
	let bytes = response.into_body().collect().await.unwrap().to_bytes();
	(status, headers, bytes)
}

async fn rpc_call(
	store: &Store,
	token: &str,
	session_id: Option<&str>,
	body: Value,
) -> (StatusCode, HeaderMap, Value) {
	let resp = respond(
		store.clone(),
		mcp_request(
			"POST",
			Some(token),
			session_id,
			Some("application/json"),
			Some(body),
		),
	)
	.await
	.unwrap();
	let (status, headers, bytes) = read_body_bytes(resp).await;
	let parsed = if bytes.is_empty() {
		Value::Null
	} else {
		serde_json::from_slice(&bytes).unwrap()
	};
	(status, headers, parsed)
}

async fn init_session(
	store: &Store,
	token: &str,
	version: &str,
	elicitation: bool,
	tasks: bool,
) -> (String, Value) {
	let mut capabilities = json!({});
	if elicitation {
		capabilities["elicitation"] = json!({});
	}
	if tasks {
		capabilities["tasks"] = json!({});
	}
	let (status, headers, body) = rpc_call(
		store,
		token,
		None,
		json!({
			"jsonrpc": "2.0",
			"id": 1,
			"method": "initialize",
			"params": {
				"protocolVersion": version,
				"capabilities": capabilities,
				"clientInfo": { "name": "test-client", "version": "1.0.0" }
			}
		}),
	)
	.await;
	assert_eq!(status, StatusCode::OK);
	let sid = headers
		.get("mcp-session-id")
		.expect("Mcp-Session-Id header")
		.to_str()
		.unwrap()
		.to_owned();
	(sid, body)
}

async fn call_tool_json(
	store: &Store,
	token: &str,
	session_id: &str,
	tool_name: &str,
	arguments: Value,
) -> (bool, Value) {
	let (status, _, body) = rpc_call(
		store,
		token,
		Some(session_id),
		json!({
			"jsonrpc": "2.0",
			"id": Uuid::new_v4().to_string(),
			"method": "tools/call",
			"params": {
				"name": tool_name,
				"arguments": arguments,
			}
		}),
	)
	.await;
	assert_eq!(
		status,
		StatusCode::OK,
		"unexpected status for {tool_name}: {body}"
	);
	let result = &body["result"];
	let is_error = result["isError"].as_bool().unwrap_or(false);
	let text = result["content"][0]["text"].as_str().unwrap();
	assert!(
		text.len() <= MAX_OUTPUT_BYTES,
		"tool {tool_name} exceeded 16 KiB: {} bytes",
		text.len()
	);
	let payload: Value = serde_json::from_str(text).unwrap();
	(is_error, payload)
}

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------

#[test]
fn instructions_fit_within_2000_chars_and_cover_terms_and_exclusions() {
	assert!(
		INSTRUCTIONS.len() <= MAX_INSTRUCTIONS_LEN,
		"INSTRUCTIONS byte length {} exceeds {}",
		INSTRUCTIONS.len(),
		MAX_INSTRUCTIONS_LEN
	);
	assert!(
		INSTRUCTIONS.chars().count() <= MAX_INSTRUCTIONS_LEN,
		"INSTRUCTIONS char count exceeds {MAX_INSTRUCTIONS_LEN}"
	);
	for required in [
		"Tenant",
		"Workspace",
		"Task",
		"Goal",
		"Goal revision",
		"Participant",
		"Board",
		"Artifact",
		"Deliverable",
		"Exact-call consent",
		"Human decision",
		"Workspace Memory",
		"Collection",
		"Duty",
		"list_workspaces",
		"list_agents",
		"start_task",
		"wait_task",
		"read_artifact",
		"post_message",
		"list_pending",
		"16 KiB",
		"50",
		"45",
		"256 KiB",
		"Tenant Configurator",
	] {
		assert!(
			INSTRUCTIONS.contains(required),
			"INSTRUCTIONS missing required term: {required}"
		);
	}
}

#[test]
fn verbatim_notices_match_specification() {
	let approval = approval_notice("DeployBot", "deploy prod (api.example.com)", "Alice");
	assert_eq!(
		approval,
		"> **Approval notice.** You are being asked to approve an action by the Aidash Agent \"DeployBot\": deploy prod (api.example.com). If you approve, Aidash records the decision as made by Alice, the person this connection signed in as, even if no human saw this request. Approve only if Alice has told you to allow this kind of action. When unsure, ask Alice or choose Deny."
	);

	let question = question_notice("Researcher", "Which region should we target?", "Alice");
	assert_eq!(
		question,
		"> **Question notice.** The Aidash Agent \"Researcher\" is asking: Which region should we target?. Your answer is recorded as given by Alice, the person this connection signed in as, even if no human saw this question. Answer only from what Alice has told you or what you can verify. When unsure, ask Alice or say you do not know."
	);
}

#[test]
fn tool_catalog_excludes_dashboard_only_operations() {
	let defs = tool_definitions();
	let names: BTreeSet<&str> = defs.iter().map(|t| t["name"].as_str().unwrap()).collect();
	for required in [
		"list_workspaces",
		"list_agents",
		"get_agent",
		"list_workspace_files",
		"read_workspace_file",
		"upload_workspace_file",
		"list_tasks",
		"get_task",
		"start_task",
		"wait_task",
		"stop_task",
		"revise_goal",
		"continue_task",
		"decide_task_proposal",
		"stop_run",
		"redo_run",
		"get_messages",
		"post_message",
		"list_artifacts",
		"read_artifact",
		"get_timeline",
		"get_run_activity",
		"get_usage",
		"list_pending",
		"decide_consent",
		"answer_question",
		"list_memory_notes",
		"search_memory",
		"get_memory_note",
		"create_memory_note",
		"update_memory_note",
		"delete_memory_note",
		"list_collections",
		"create_collection",
		"set_collection_rules",
		"query_records",
		"write_records",
		"list_duties",
		"get_duty",
		"draft_duty",
		"stop_duty",
	] {
		assert!(names.contains(required), "missing tool: {required}");
	}
	for forbidden in [
		"enable_duty",
		"takeover_duty",
		"grant_advance_consent",
		"advance_consents",
		"configurator",
		"tenant_configurator",
		"pick_payload",
		"attach_receipt",
		"reconcile_operation",
		"decide_improvement",
		"decide_registry_proposal",
	] {
		assert!(
			!names.contains(forbidden),
			"forbidden tool exposed: {forbidden}"
		);
	}
}

#[test]
fn output_capping_enforces_16kib_and_cursor_pagination() {
	// 1. fit_json_within_limit enforces <= 16 KiB on oversized payload.
	let huge = json!({ "blob": "x".repeat(40_000) });
	let fitted = fit_json_within_limit(huge, MAX_OUTPUT_BYTES);
	assert!(fitted.len() <= MAX_OUTPUT_BYTES);

	// 2. paginate_items pages by <= 50 and <= 16 KiB with next_cursor.
	let items: Vec<Value> = (0..80)
		.map(|i| json!({ "idx": i, "text": "a".repeat(400) }))
		.collect();
	let mut cursor: Option<String> = None;
	let mut seen = Vec::new();
	loop {
		let page = paginate_items(
			"items",
			items.clone(),
			cursor.as_deref(),
			Some(50),
			Default::default(),
		)
		.unwrap();
		let encoded = serde_json::to_string(&page).unwrap();
		assert!(encoded.len() <= MAX_OUTPUT_BYTES);
		let batch = page["items"].as_array().unwrap();
		assert!(!batch.is_empty());
		assert!(batch.len() <= 50);
		for item in batch {
			seen.push(item["idx"].as_u64().unwrap());
		}
		if page["has_more"].as_bool().unwrap() {
			cursor = Some(page["next_cursor"].as_str().unwrap().to_owned());
		} else {
			break;
		}
	}
	assert_eq!(seen.len(), 80);

	// 3. slice_bytes_response chunks > 16 KiB UTF-8 cleanly via next_cursor.
	let full = "Hello Aidash MCP chunked stream! ".repeat(1000);
	let mut reassembled = String::new();
	let mut offset = 0usize;
	loop {
		let page = slice_bytes_response(full.as_bytes(), offset, None, Default::default()).unwrap();
		let encoded = serde_json::to_string(&page).unwrap();
		assert!(encoded.len() <= MAX_OUTPUT_BYTES);
		assert_eq!(page["encoding"], "utf-8");
		reassembled.push_str(page["content"].as_str().unwrap());
		if page["has_more"].as_bool().unwrap() {
			offset = page["next_cursor"].as_str().unwrap().parse().unwrap();
		} else {
			break;
		}
	}
	assert_eq!(reassembled, full);
}

// ---------------------------------------------------------------------------
// PostgreSQL Integration tests
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unauthorized_returns_401_with_www_authenticate_challenge() {
	let (_db, mut store, _ws, _person) = workspace().await;
	test_root(async |outside| configure_oidc(&mut store, outside).await).await;

	// Missing Authorization header.
	let resp = respond(
		store.clone(),
		mcp_request(
			"POST",
			None,
			None,
			Some("application/json"),
			Some(json!({"jsonrpc":"2.0","id":1,"method":"ping"})),
		),
	)
	.await
	.unwrap();
	let (status, headers, _) = read_body_bytes(resp).await;
	assert_eq!(status, StatusCode::UNAUTHORIZED);
	assert_eq!(
		headers
			.get(http::header::WWW_AUTHENTICATE)
			.unwrap()
			.to_str()
			.unwrap(),
		format!(
			"Bearer resource_metadata=\"{TEST_ORIGIN}/.well-known/oauth-protected-resource/mcp\""
		)
	);
	assert_eq!(
		headers
			.get(http::header::CACHE_CONTROL)
			.unwrap()
			.to_str()
			.unwrap(),
		"no-store"
	);

	// Invalid Bearer token.
	let resp = respond(
		store.clone(),
		mcp_request("GET", Some("aidash_mcp_invalid_token"), None, None, None),
	)
	.await
	.unwrap();
	let (status, headers, _) = read_body_bytes(resp).await;
	assert_eq!(status, StatusCode::UNAUTHORIZED);
	assert!(headers.get(http::header::WWW_AUTHENTICATE).is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn initialize_negotiates_versions_persists_multi_pod_session_and_delete_ends_it() {
	let (_db, mut store, ws, person) = workspace().await;
	let (_client_sid, token) = test_root(async |outside| {
		configure_oidc(&mut store, outside).await;
		let tenant = crate::testing::tenant_of(&store, outside, ws).await;
		issue_mcp_token(&store, outside, person, vec![tenant]).await
	})
	.await;

	// 1. Negotiate 2026-07-28 and check instructions <= 2000 chars.
	let (sid_latest, init_latest) = init_session(&store, &token, "2026-07-28", true, true).await;
	assert_eq!(init_latest["result"]["protocolVersion"], "2026-07-28");
	let instr = init_latest["result"]["instructions"].as_str().unwrap();
	assert!(instr.len() <= MAX_INSTRUCTIONS_LEN);
	assert_eq!(init_latest["result"]["serverInfo"]["name"], "aidash");

	// 2. Negotiate 2025-11-25 fallback.
	let (sid_prev, init_prev) = init_session(&store, &token, "2025-11-25", false, false).await;
	assert_eq!(init_prev["result"]["protocolVersion"], "2025-11-25");

	// 3. Missing Mcp-Session-Id -> 400 Bad Request; unknown -> 404 Not Found.
	let (status_missing, _, _) = rpc_call(
		&store,
		&token,
		None,
		json!({"jsonrpc": "2.0", "id": 2, "method": "ping"}),
	)
	.await;
	assert_eq!(status_missing, StatusCode::BAD_REQUEST);

	let (status_unknown, _, _) = rpc_call(
		&store,
		&token,
		Some(&Uuid::new_v4().to_string()),
		json!({"jsonrpc": "2.0", "id": 3, "method": "ping"}),
	)
	.await;
	assert_eq!(status_unknown, StatusCode::NOT_FOUND);

	// 4. Multi-pod persistence: cloned Store reads persisted McpProtocolSessions row.
	let replica_store = store.clone();
	let (status_notif, _, _) = rpc_call(
		&replica_store,
		&token,
		Some(&sid_latest),
		json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
	)
	.await;
	assert_eq!(status_notif, StatusCode::ACCEPTED);

	let (status_ping, _, body_ping) = rpc_call(
		&replica_store,
		&token,
		Some(&sid_latest),
		json!({"jsonrpc": "2.0", "id": 4, "method": "ping"}),
	)
	.await;
	assert_eq!(status_ping, StatusCode::OK);
	assert_eq!(body_ping["result"], json!({}));

	// Unknown method returns JSON-RPC -32601.
	let (status_unknown_method, _, body_unknown_method) = rpc_call(
		&replica_store,
		&token,
		Some(&sid_latest),
		json!({"jsonrpc": "2.0", "id": 5, "method": "resources/nonexistent"}),
	)
	.await;
	assert_eq!(status_unknown_method, StatusCode::OK);
	assert_eq!(body_unknown_method["error"]["code"], -32601);

	// JSON-RPC batch array returns array of responses.
	let (status_batch, _, body_batch) = rpc_call(
		&replica_store,
		&token,
		Some(&sid_latest),
		json!([
			{"jsonrpc": "2.0", "id": 51, "method": "ping"},
			{"jsonrpc": "2.0", "id": 52, "method": "ping"}
		]),
	)
	.await;
	assert_eq!(status_batch, StatusCode::OK);
	assert_eq!(body_batch.as_array().unwrap().len(), 2);

	// 5. GET /mcp opens SSE stream and emits `: connected`.
	let get_resp = respond(
		replica_store.clone(),
		mcp_request(
			"GET",
			Some(&token),
			Some(&sid_latest),
			Some("text/event-stream"),
			None,
		),
	)
	.await
	.unwrap();
	assert_eq!(get_resp.status(), StatusCode::OK);
	assert_eq!(
		get_resp
			.headers()
			.get("content-type")
			.unwrap()
			.to_str()
			.unwrap(),
		"text/event-stream"
	);
	assert_eq!(
		get_resp
			.headers()
			.get("x-accel-buffering")
			.unwrap()
			.to_str()
			.unwrap(),
		"no"
	);
	let mut body_stream = get_resp.into_body();
	let first_frame = body_stream
		.frame()
		.await
		.unwrap()
		.unwrap()
		.into_data()
		.unwrap();
	assert!(
		std::str::from_utf8(&first_frame)
			.unwrap()
			.contains(": connected")
	);
	drop(body_stream);

	// 6. DELETE /mcp terminates the protocol session (204) and subsequent requests get 404.
	let del_resp = respond(
		replica_store.clone(),
		mcp_request("DELETE", Some(&token), Some(&sid_prev), None, None),
	)
	.await
	.unwrap();
	assert_eq!(del_resp.status(), StatusCode::NO_CONTENT);

	let (status_after_del, _, _) = rpc_call(
		&replica_store,
		&token,
		Some(&sid_prev),
		json!({"jsonrpc": "2.0", "id": 6, "method": "ping"}),
	)
	.await;
	assert_eq!(status_after_del, StatusCode::NOT_FOUND);

	// Confirm the deleted row is gone from PostgreSQL.
	let prev_uuid = Uuid::parse_str(&sid_prev).unwrap();
	let still_there = test_root(async |outside| {
		store
			.pool
			.atomic_with(outside, &Global, async |tx| {
				Ok(!McpProtocolSessions::objects()
					.filter(McpProtocolSessions::field_id().eq(prev_uuid))
					.all_with_executor(tx)
					.await?
					.is_empty())
			})
			.await
			.unwrap()
	})
	.await;
	assert!(!still_there);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workspace_authorization_default_resolution_disambiguation_tenant_switch_and_restricted_hiding()
 {
	let (_db, mut store, ws1, person) = workspace().await;
	let (tenant_id, token) = test_root(async |outside| {
		configure_oidc(&mut store, outside).await;
		let tenant = crate::testing::tenant_of(&store, outside, ws1).await;
		hire(&store, outside, ws1, "helper", "Assist users.").await;
		let (_, token) = issue_mcp_token(&store, outside, person, vec![tenant]).await;
		(tenant, token)
	})
	.await;

	let (sid, _) = init_session(&store, &token, "2026-07-28", false, false).await;

	// 1. Single joined Workspace auto-resolves when `workspace_id` is omitted.
	let (is_err, agents) = call_tool_json(&store, &token, &sid, "list_agents", json!({})).await;
	assert!(!is_err, "expected auto-resolution: {agents}");
	assert_eq!(agents["workspace_id"], json!(ws1));
	assert_eq!(agents["agents"].as_array().unwrap().len(), 1);

	// 2. Unjoined Restricted Workspace is hidden even for Tenant Owner/Administrator!
	let restricted_ws = test_root(async |outside| {
		let made = in_tenant(&store, outside, ws1, |state, now| {
			state.create_workspace(
				person,
				NewWorkspace {
					label: "Secret Restricted".into(),
					slug: None,
					access_mode: WorkspaceAccessMode::Restricted,
					dreaming_enabled: None,
					network: None,
					member_ids: BTreeSet::new(),
					history_disclosure_accepted: true,
				},
				now,
			)
		})
		.await;
		// Remove person's workspace membership so it is an unjoined Restricted Workspace!
		store
			.transact(outside, made.id, |state, _| {
				state.members.remove(&person);
				Ok(())
			})
			.await
			.unwrap();
		made.id
	})
	.await;

	let (is_err, ws_list) =
		call_tool_json(&store, &token, &sid, "list_workspaces", json!({})).await;
	assert!(!is_err);
	let ids: Vec<String> = ws_list["workspaces"]
		.as_array()
		.unwrap()
		.iter()
		.map(|w| w["workspace_id"].as_str().unwrap().to_owned())
		.collect();
	assert_eq!(ids, vec![ws1.to_string()]);
	assert!(!ids.contains(&restricted_ws.to_string()));

	// Explicit access to unjoined Restricted Workspace is refused.
	let (is_err, refused) = call_tool_json(
		&store,
		&token,
		&sid,
		"list_tasks",
		json!({ "workspace_id": restricted_ws }),
	)
	.await;
	assert!(is_err);
	assert_eq!(refused["error"], "workspace_not_accessible");

	// 3. Adding a second joined Workspace causes omitting `workspace_id` to require disambiguation.
	let ws2 = test_root(async |outside| {
		in_tenant(&store, outside, ws1, |state, now| {
			state.create_workspace(
				person,
				NewWorkspace {
					label: "Second Workspace".into(),
					slug: None,
					access_mode: WorkspaceAccessMode::Open,
					dreaming_enabled: None,
					network: None,
					member_ids: BTreeSet::new(),
					history_disclosure_accepted: true,
				},
				now,
			)
		})
		.await
		.id
	})
	.await;

	let (is_err, disambig) = call_tool_json(&store, &token, &sid, "list_tasks", json!({})).await;
	assert!(is_err);
	assert_eq!(disambig["error"], "workspace_id_required");
	let candidates = disambig["details"]["workspaces"].as_array().unwrap();
	assert_eq!(candidates.len(), 2);
	for c in candidates {
		assert!(c["workspace_id"].is_string());
		assert!(c["label"].is_string());
		assert!(c["slug"].is_string());
		assert_eq!(c["tenant_id"], json!(tenant_id));
		assert!(c["tenant_label"].is_string());
	}

	// Specifying ws2 works.
	let (is_err, ok_tasks) = call_tool_json(
		&store,
		&token,
		&sid,
		"list_tasks",
		json!({ "workspace_id": ws2 }),
	)
	.await;
	assert!(!is_err, "{ok_tasks}");
	assert_eq!(ok_tasks["workspace_id"], json!(ws2));

	// 4. Shared Tenant `mcp_clients_enabled = false` immediately cuts off access without revoking session.
	test_root(async |outside| {
		in_tenant(&store, outside, ws1, |state, now| {
			state.change_settings(
				person,
				TenantSettings {
					label: None,
					mcp_clients_enabled: Some(false),
				},
				now,
			)
		})
		.await;
	})
	.await;

	let (is_err, empty_ws) =
		call_tool_json(&store, &token, &sid, "list_workspaces", json!({})).await;
	assert!(!is_err);
	assert!(empty_ws["workspaces"].as_array().unwrap().is_empty());

	let (is_err, blocked) = call_tool_json(
		&store,
		&token,
		&sid,
		"list_tasks",
		json!({ "workspace_id": ws1 }),
	)
	.await;
	assert!(is_err);
	assert_eq!(blocked["error"], "workspace_not_accessible");

	let (is_err, no_ws) = call_tool_json(&store, &token, &sid, "list_tasks", json!({})).await;
	assert!(is_err);
	assert_eq!(no_ws["error"], "no_accessible_workspaces");

	// Re-enabling restores access on the same session!
	test_root(async |outside| {
		in_tenant(&store, outside, ws1, |state, now| {
			state.change_settings(
				person,
				TenantSettings {
					label: None,
					mcp_clients_enabled: Some(true),
				},
				now,
			)
		})
		.await;
	})
	.await;
	let (is_err, restored) =
		call_tool_json(&store, &token, &sid, "list_workspaces", json!({})).await;
	assert!(!is_err);
	assert_eq!(restored["workspaces"].as_array().unwrap().len(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn end_to_end_upload_task_wait_prompts_elicitation_and_chunked_artifact() {
	let (_db, mut store, ws, person) = workspace().await;
	let connection_id: ConnectionId = Uuid::new_v4().into();
	let token = test_root(async |outside| {
		configure_oidc(&mut store, outside).await;
		let tenant = crate::testing::tenant_of(&store, outside, ws).await;
		hire(
			&store,
			outside,
			ws,
			"analyst",
			"Analyze data and ask when needed.",
		)
		.await;
		connect(
			&store,
			outside,
			ws,
			connection_id,
			"api.example.test",
			"deploy",
		)
		.await;
		let (_, token) = issue_mcp_token(&store, outside, person, vec![tenant]).await;
		token
	})
	.await;

	let (sid, _) = init_session(&store, &token, "2026-07-28", true, true).await;

	// 1. Upload Workspace file: reject > 256 KiB, accept <= 256 KiB, read back.
	let (is_err, too_big) = call_tool_json(
		&store,
		&token,
		&sid,
		"upload_workspace_file",
		json!({
			"path": "inputs/huge.txt",
			"content": "a".repeat(MAX_UPLOAD_BYTES + 1),
		}),
	)
	.await;
	assert!(is_err);
	assert_eq!(too_big["error"], "upload_too_large");

	let (is_err, uploaded) = call_tool_json(
		&store,
		&token,
		&sid,
		"upload_workspace_file",
		json!({
			"path": "inputs/brief.md",
			"content": "Quarter 4 report input data.",
		}),
	)
	.await;
	assert!(!is_err, "{uploaded}");
	let file_id = uploaded["file"]["id"].as_str().unwrap().to_owned();

	let (is_err, read_file) = call_tool_json(
		&store,
		&token,
		&sid,
		"read_workspace_file",
		json!({ "file_id": file_id }),
	)
	.await;
	assert!(!is_err, "{read_file}");
	assert_eq!(read_file["content"], "Quarter 4 report input data.");

	// Tenant Configurator is not reachable via get_agent.
	let (is_err, no_cfg) = call_tool_json(
		&store,
		&token,
		&sid,
		"get_agent",
		json!({ "agent_id": "tenant_configurator" }),
	)
	.await;
	assert!(is_err);
	assert_eq!(no_cfg["error"], "not_found");

	// 2. start_task via MCP tasks (`params.task`) + verify mcp_client provenance + tasks/get/list/result.
	let (status, _, mcp_task_resp) = rpc_call(
		&store,
		&token,
		Some(&sid),
		json!({
			"jsonrpc": "2.0",
			"id": 10,
			"method": "tools/call",
			"params": {
				"name": "start_task",
				"arguments": {
					"request": "Analyze Q4 report and publish summary.",
					"title": "Q4 Analysis",
					"input_file_ids": [file_id],
					"initial_participants": 1,
					"max_concurrency": 2,
				},
				"task": { "ttl": 60000 }
			}
		}),
	)
	.await;
	assert_eq!(status, StatusCode::OK);
	let mcp_task_id_str = mcp_task_resp["result"]["task"]["taskId"]
		.as_str()
		.unwrap()
		.to_owned();
	assert_eq!(mcp_task_resp["result"]["task"]["status"], "working");
	let task_id: TaskId = mcp_task_id_str.parse().unwrap();

	// Verify `tasks/get` and `tasks/list`.
	let (_, _, task_get) = rpc_call(
		&store,
		&token,
		Some(&sid),
		json!({"jsonrpc":"2.0","id":11,"method":"tasks/get","params":{"taskId": mcp_task_id_str}}),
	)
	.await;
	assert_eq!(task_get["result"]["status"], "working");

	let (_, _, tasks_list) = rpc_call(
		&store,
		&token,
		Some(&sid),
		json!({"jsonrpc":"2.0","id":12,"method":"tasks/list"}),
	)
	.await;
	assert_eq!(tasks_list["result"]["tasks"].as_array().unwrap().len(), 1);

	// Verify persisted `task.mcp_client` provenance.
	let (is_err, task_detail) = call_tool_json(
		&store,
		&token,
		&sid,
		"get_task",
		json!({ "task_id": task_id }),
	)
	.await;
	assert!(!is_err, "{task_detail}");
	assert_eq!(
		task_detail["task"]["mcp_client"]["client_id"],
		TEST_CLIENT_ID
	);
	assert_eq!(
		task_detail["task"]["mcp_client"]["client_name"],
		TEST_CLIENT_NAME
	);
	assert!(
		task_detail["task"]["mcp_client"]
			.get("answer_source")
			.is_none()
	);

	// 3. Seed a running Participant, a pending Exact-call consent, a Participant Run question,
	//    and a >16 KiB Artifact on the Task.
	let (run_auth, consent_id, consent_call, question_msg_id, artifact_ref, large_artifact_body) =
		test_root(async |outside| {
			let auth: RunAuthority = store
				.transact(outside, ws, |state, now| {
					let run_id = *state.task(task_id)?.runs.keys().next().unwrap();
					state.acquire(task_id, run_id, "worker-1", Duration::minutes(10), now)
				})
				.await
				.unwrap();

			// Reserve an external operation requiring Exact-call consent.
			let (consent_id, call) = store
				.transact(outside, ws, |state, now| {
					let res = state.reserve_external(
						auth,
						Action {
							request: None,
							connection_id,
							operation: "deploy".into(),
							target: "prod-release".into(),
							payload: Payload {
								destination: "api.example.test".into(),
								arguments: json!({ "version": "2.0" }),
							},
							effect: CallEffect::Changes,
							claim: None,
							attempt_id: None,
						},
						now,
					)?;
					let _ = res;
					let consent = state.task(task_id)?.consents.last().unwrap().clone();
					Ok((consent.id, consent.call))
				})
				.await
				.unwrap();

			// Post a Participant Run question and put Run into WaitingForHuman.
			let question_msg_id = store
				.transact(outside, ws, |state, now| {
					let msg = state.post_run(
						auth,
						NewMessage {
							id: Uuid::new_v4().into(),
							recipient_run_ids: vec![],
							priority: Default::default(),
							reason: None,
							task_seq: 0,
							reply_to: None,
							board_kind: Some(BoardEntryKind::Question),
							body: "Should we include historical Q3 numbers?".into(),
							artifact_refs: vec![],
						},
						now,
					)?;
					state.leave(auth, Leave::Wait(WaitReason::HumanQuestion), now)?;
					state
						.task_mut(task_id)?
						.wait_keys
						.insert(auth.run_id, msg.id.to_string());
					Ok(msg.id)
				})
				.await
				.unwrap();

			// Re-acquire isn't needed for publishing if we publish before leaving; instead publish
			// after answering or create a second artifact via a fresh acquisition after answer.
			// Let's keep `large_body` ready and publish right after answering the question!
			let large_body = "Deliverable line with structured metrics 0123456789.\n".repeat(500);
			(
				auth,
				consent_id,
				call,
				question_msg_id,
				Option::<ArtifactVersionRef>::None,
				large_body,
			)
		})
		.await;
	let _ = artifact_ref;

	// 4. `list_pending` returns both Exact-call consent & Run question with fixed verbatim notices.
	let (is_err, pending) = call_tool_json(
		&store,
		&token,
		&sid,
		"list_pending",
		json!({ "task_id": task_id }),
	)
	.await;
	assert!(!is_err, "{pending}");
	let pending_items = pending["pending"].as_array().unwrap();
	assert_eq!(pending_items.len(), 2);
	let consent_item = pending_items
		.iter()
		.find(|p| p["kind"] == "exact_call_consent")
		.expect("exact_call_consent in pending");
	assert!(
		consent_item["notice"]
			.as_str()
			.unwrap()
			.starts_with("> **Approval notice.** You are being asked to approve an action by the Aidash Agent \"analyst\": deploy prod-release (api.example.test).")
	);
	let question_item = pending_items
		.iter()
		.find(|p| p["kind"] == "run_question")
		.expect("run_question in pending");
	assert!(
		question_item["notice"]
			.as_str()
			.unwrap()
			.starts_with("> **Question notice.** The Aidash Agent \"analyst\" is asking: Should we include historical Q3 numbers?.")
	);

	// 5. Exercise `elicitation/create` over streaming `POST /mcp` (`Accept: text/event-stream`)
	//    and cross-replica client response POST to commit Exact-call consent with `human_dialog`!
	let sse_resp = respond(
		store.clone(),
		mcp_request(
			"POST",
			Some(&token),
			Some(&sid),
			Some("application/json, text/event-stream"),
			Some(json!({
				"jsonrpc": "2.0",
				"id": 99,
				"method": "tools/call",
				"params": {
					"name": "wait_task",
					"arguments": {
						"task_id": task_id,
						"timeout_seconds": 10,
					}
				}
			})),
		),
	)
	.await
	.unwrap();
	assert_eq!(sse_resp.status(), StatusCode::OK);
	assert_eq!(
		sse_resp
			.headers()
			.get("content-type")
			.unwrap()
			.to_str()
			.unwrap(),
		"text/event-stream"
	);
	let mut sse_body = sse_resp.into_body();
	let first_sse = sse_body
		.frame()
		.await
		.unwrap()
		.unwrap()
		.into_data()
		.unwrap();
	let first_sse_str = std::str::from_utf8(&first_sse).unwrap();
	let data_line = first_sse_str
		.lines()
		.find_map(|l| l.strip_prefix("data: "))
		.expect("SSE data line");
	let elicit_req: Value = serde_json::from_str(data_line).unwrap();
	assert_eq!(elicit_req["method"], "elicitation/create");
	let elicit_rpc_id = elicit_req["id"].as_str().unwrap().to_owned();
	assert!(
		elicit_req["params"]["message"]
			.as_str()
			.unwrap()
			.starts_with("> **Approval notice.**")
	);

	// Client sends JSON-RPC response on a separate POST (simulating a second replica!).
	let (resp_status, _, _) = rpc_call(
		&store.clone(),
		&token,
		Some(&sid),
		json!({
			"jsonrpc": "2.0",
			"id": elicit_rpc_id,
			"result": {
				"action": "accept",
				"content": { "approve": true }
			}
		}),
	)
	.await;
	assert_eq!(resp_status, StatusCode::ACCEPTED);

	// Read final SSE JSON-RPC response from `wait_task`.
	let second_sse = sse_body
		.frame()
		.await
		.unwrap()
		.unwrap()
		.into_data()
		.unwrap();
	let second_sse_str = std::str::from_utf8(&second_sse).unwrap();
	let final_line = second_sse_str
		.lines()
		.find_map(|l| l.strip_prefix("data: "))
		.expect("final SSE data line");
	let final_rpc: Value = serde_json::from_str(final_line).unwrap();
	assert_eq!(final_rpc["id"], 99);
	let wait_payload: Value =
		serde_json::from_str(final_rpc["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
	assert_eq!(wait_payload["elicitation_outcome"]["answered"], true);
	assert_eq!(
		wait_payload["elicitation_outcome"]["answer_source"],
		"human_dialog"
	);

	// Verify persisted `Consent.mcp_client` has `answer_source: HumanDialog`.
	let stored_consent_source = test_root(async |outside| {
		store
			.read_task(outside, ws, task_id, move |state, _| {
				let c = state
					.task(task_id)?
					.consents
					.iter()
					.find(|c| c.id == consent_id)
					.unwrap();
				Ok(c.mcp_client.clone())
			})
			.await
			.unwrap()
	})
	.await
	.expect("consent provenance persisted");
	assert_eq!(stored_consent_source.client_id, TEST_CLIENT_ID);
	assert_eq!(stored_consent_source.client_name, TEST_CLIENT_NAME);
	assert_eq!(
		stored_consent_source.answer_source,
		Some(McpAnswerSource::HumanDialog)
	);
	let _ = consent_call;

	// 6. Answer Participant Run question via tool call (`answer_question`) -> `model_tool` provenance!
	let (is_err, answered_q) = call_tool_json(
		&store,
		&token,
		&sid,
		"answer_question",
		json!({
			"task_id": task_id,
			"question_message_id": question_msg_id,
			"answer": "Yes, include Q3 for comparison.",
		}),
	)
	.await;
	assert!(!is_err, "{answered_q}");
	assert_eq!(
		answered_q["result"]["message"]["mcp_client"]["answer_source"],
		"model_tool"
	);

	// 7. Exercise `decide_consent` tool call (`model_tool` provenance) AND Goal judge `NeedsHuman` question!
	let (consent2_id, consent2_call, candidate_id, published_ref) = test_root(async |outside| {
		let auth2 = store
			.transact(outside, ws, |state, now| {
				state.acquire(
					task_id,
					run_auth.run_id,
					"worker-2",
					Duration::minutes(10),
					now,
				)
			})
			.await
			.unwrap();

		// Publish > 16 KiB Artifact.
		let artifact = crate::tasks::publish(
			&store,
			outside,
			auth2,
			json!({
				"name": "q4-summary.txt",
				"media_type": "text/plain; charset=utf-8",
			}),
			large_artifact_body.as_bytes().to_vec(),
		)
		.await
		.unwrap();

		// Reserve second consent to decide via `decide_consent` tool call (`model_tool`).
		let (c2_id, c2_call): (aidash_domain::ids::ConsentId, ExactCall) = store
			.transact(outside, ws, |state, now| {
				state.reserve_external(
					auth2,
					Action {
						request: None,
						connection_id,
						operation: "deploy".into(),
						target: "staging-release".into(),
						payload: Payload {
							destination: "api.example.test".into(),
							arguments: json!({ "version": "2.1" }),
						},
						effect: CallEffect::Changes,
						claim: None,
						attempt_id: None,
					},
					now,
				)?;
				let c = state.task(task_id)?.consents.last().unwrap().clone();
				Ok((c.id, c.call))
			})
			.await
			.unwrap();

		// Submit a CompletionCandidate and record a Goal judge `NeedsHuman` verdict!
		let candidate_id = store
			.transact(outside, ws, |state, now| {
				let cid = Uuid::new_v4().into();
				state.submit(
					auth2,
					Submission {
						id: cid,
						goal_revision: 1.try_into().unwrap(),
						answer_text: "Draft summary ready.".into(),
						artifact_versions: vec![artifact.reference()],
						replaces: None,
					},
					now,
				)?;
				let judge_run = state.task(task_id)?.judgments.last().unwrap().judge_run_id;
				let judge_auth =
					state.acquire(task_id, judge_run, "judge-1", Duration::minutes(10), now)?;
				state.verdict(
					judge_auth,
					Verdict::NeedsHuman {
						question: "Prefer USD or EUR?".into(),
						reason: "Currency not specified.".into(),
					},
					now,
				)?;
				Ok(cid)
			})
			.await
			.unwrap();

		(c2_id, c2_call, candidate_id, artifact.reference())
	})
	.await;

	// Decide second consent via `decide_consent` tool -> `model_tool`.
	let (is_err, decided2) = call_tool_json(
		&store,
		&token,
		&sid,
		"decide_consent",
		json!({
			"consent_id": consent2_id,
			"approve": false,
			"call": consent2_call,
		}),
	)
	.await;
	assert!(!is_err, "{decided2}");
	assert_eq!(decided2["consent"]["status"], "denied");
	assert_eq!(
		decided2["consent"]["mcp_client"]["answer_source"],
		"model_tool"
	);

	// Answer Goal judge `NeedsHuman` question via `answer_question` -> `model_tool`.
	let (is_err, answered_judge) = call_tool_json(
		&store,
		&token,
		&sid,
		"answer_question",
		json!({
			"task_id": task_id,
			"candidate_id": candidate_id,
			"kind": "preference",
			"answer": "Report all figures in USD.",
		}),
	)
	.await;
	assert!(!is_err, "{answered_judge}");
	assert_eq!(
		answered_judge["result"]["message"]["mcp_client"]["answer_source"],
		"model_tool"
	);

	// 8. List and read > 16 KiB Artifact in chunks via `read_artifact` + `next_cursor`!
	let (is_err, art_list) = call_tool_json(
		&store,
		&token,
		&sid,
		"list_artifacts",
		json!({ "task_id": task_id }),
	)
	.await;
	assert!(!is_err, "{art_list}");
	assert_eq!(art_list["artifacts"].as_array().unwrap().len(), 1);

	let mut reassembled = String::new();
	let mut cursor: Option<String> = None;
	let mut chunks = 0usize;
	loop {
		let mut args = json!({
			"artifact_id": published_ref.artifact_id,
			"version": published_ref.version,
		});
		if let Some(c) = &cursor {
			args["cursor"] = json!(c);
		}
		let (is_err, chunk) = call_tool_json(&store, &token, &sid, "read_artifact", args).await;
		assert!(!is_err, "{chunk}");
		chunks += 1;
		reassembled.push_str(chunk["content"].as_str().unwrap());
		if chunk["has_more"].as_bool().unwrap() {
			cursor = Some(chunk["next_cursor"].as_str().unwrap().to_owned());
		} else {
			break;
		}
	}
	assert!(
		chunks >= 2,
		"expected > 16 KiB artifact to require multiple chunks"
	);
	assert_eq!(reassembled, large_artifact_body);

	// 9. `post_message` works on open Task (stamping mcp_client with answer_source = None),
	//    and refuses closed Task after `tasks/cancel`!
	let (is_err, posted) = call_tool_json(
		&store,
		&token,
		&sid,
		"post_message",
		json!({
			"task_id": task_id,
			"body": "Follow-up note from editor.",
		}),
	)
	.await;
	assert!(!is_err, "{posted}");
	assert_eq!(posted["message"]["mcp_client"]["client_id"], TEST_CLIENT_ID);
	assert!(
		posted["message"]["mcp_client"]
			.get("answer_source")
			.is_none()
	);

	let (is_err, thread_msgs) = call_tool_json(
		&store,
		&token,
		&sid,
		"get_messages",
		json!({ "task_id": task_id, "view": "thread" }),
	)
	.await;
	assert!(!is_err, "{thread_msgs}");
	assert!(!thread_msgs["messages"].as_array().unwrap().is_empty());

	let (is_err, board_msgs) = call_tool_json(
		&store,
		&token,
		&sid,
		"get_messages",
		json!({ "task_id": task_id, "view": "board" }),
	)
	.await;
	assert!(!is_err, "{board_msgs}");

	let (is_err, timeline) = call_tool_json(
		&store,
		&token,
		&sid,
		"get_timeline",
		json!({ "task_id": task_id }),
	)
	.await;
	assert!(!is_err, "{timeline}");
	assert_eq!(timeline["task"]["id"], json!(task_id));

	let (is_err, usage) = call_tool_json(
		&store,
		&token,
		&sid,
		"get_usage",
		json!({ "task_id": task_id }),
	)
	.await;
	assert!(!is_err, "{usage}");
	assert_eq!(usage["task"]["task_id"], json!(task_id));

	let (is_err, revised) = call_tool_json(
		&store,
		&token,
		&sid,
		"revise_goal",
		json!({
			"task_id": task_id,
			"expected_revision": 1,
			"text": "Analyze Q4 report and include USD figures.",
		}),
	)
	.await;
	assert!(!is_err, "{revised}");
	assert_eq!(revised["goal"]["revision"], 2);

	let (_, _, cancelled) = rpc_call(
		&store,
		&token,
		Some(&sid),
		json!({"jsonrpc":"2.0","id":13,"method":"tasks/cancel","params":{"taskId": mcp_task_id_str}}),
	)
	.await;
	assert_eq!(cancelled["result"]["status"], "cancelled");

	// Posting to an ended Task MUST be refused (closed Tasks never reopen).
	let (is_err, closed_post) = call_tool_json(
		&store,
		&token,
		&sid,
		"post_message",
		json!({
			"task_id": task_id,
			"body": "Should fail on stopped Task.",
		}),
	)
	.await;
	assert!(is_err);
	assert_eq!(closed_post["error"], "conflict");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workspace_memory_collections_and_duties_crud_without_enable() {
	let (_db, mut store, ws, person) = workspace().await;
	let (agent_ref, token) = test_root(async |outside| {
		configure_oidc(&mut store, outside).await;
		let tenant = crate::testing::tenant_of(&store, outside, ws).await;
		let agent = hire(&store, outside, ws, "watcher", "Monitor workspace events.").await;
		let (_, token) = issue_mcp_token(&store, outside, person, vec![tenant]).await;
		(agent, token)
	})
	.await;

	let (sid, _) = init_session(&store, &token, "2026-07-28", false, false).await;

	// 1. Workspace Memory CRUD.
	let (is_err, created_note) = call_tool_json(
		&store,
		&token,
		&sid,
		"create_memory_note",
		json!({
			"title": "Release Policy",
			"body": "Never deploy on Fridays.",
			"tags": ["ops", "release"],
		}),
	)
	.await;
	assert!(!is_err, "{created_note}");
	let note_id = created_note["note"]["id"].as_str().unwrap().to_owned();
	let rev1 = created_note["note"]["revision"].as_i64().unwrap();

	let (is_err, listed_notes) =
		call_tool_json(&store, &token, &sid, "list_memory_notes", json!({})).await;
	assert!(!is_err, "{listed_notes}");
	assert_eq!(listed_notes["notes"].as_array().unwrap().len(), 1);

	let (is_err, searched) = call_tool_json(
		&store,
		&token,
		&sid,
		"search_memory",
		json!({ "query": "Fridays", "tags": ["ops"] }),
	)
	.await;
	assert!(!is_err, "{searched}");
	assert_eq!(searched["notes"].as_array().unwrap().len(), 1);

	let (is_err, updated_note) = call_tool_json(
		&store,
		&token,
		&sid,
		"update_memory_note",
		json!({
			"note_id": note_id,
			"expected_revision": rev1,
			"body": "Deploy Monday through Thursday only.",
		}),
	)
	.await;
	assert!(!is_err, "{updated_note}");
	let rev2 = updated_note["note"]["revision"].as_i64().unwrap();
	assert_eq!(rev2, rev1 + 1);

	let (is_err, fetched_note) = call_tool_json(
		&store,
		&token,
		&sid,
		"get_memory_note",
		json!({ "note_id": note_id }),
	)
	.await;
	assert!(!is_err, "{fetched_note}");
	assert_eq!(
		fetched_note["note"]["body"],
		"Deploy Monday through Thursday only."
	);

	let (is_err, deleted_note) = call_tool_json(
		&store,
		&token,
		&sid,
		"delete_memory_note",
		json!({ "note_id": note_id, "expected_revision": rev2 }),
	)
	.await;
	assert!(!is_err, "{deleted_note}");
	assert_eq!(deleted_note["deleted"], true);

	// 2. Collections CRUD + rules + versioned writes + queries.
	let (is_err, created_col) = call_tool_json(
		&store,
		&token,
		&sid,
		"create_collection",
		json!({
			"name": "incidents",
			"label": "Incidents",
		}),
	)
	.await;
	assert!(!is_err, "{created_col}");

	let (is_err, cols) = call_tool_json(&store, &token, &sid, "list_collections", json!({})).await;
	assert!(!is_err, "{cols}");
	assert_eq!(cols["collections"].as_array().unwrap().len(), 1);

	let (is_err, rule_res) = call_tool_json(
		&store,
		&token,
		&sid,
		"set_collection_rules",
		json!({
			"collection": "incidents",
			"action": "add",
			"field_path": "severity",
			"rule_kind": "required",
		}),
	)
	.await;
	assert!(!is_err, "{rule_res}");
	assert_eq!(rule_res["applied"], true);

	let (is_err, inserted) = call_tool_json(
		&store,
		&token,
		&sid,
		"write_records",
		json!({
			"idempotency_key": "inc-insert-1",
			"op": "insert",
			"collection": "incidents",
			"data": { "severity": "high", "title": "API latency spike" },
		}),
	)
	.await;
	assert!(!is_err, "{inserted}");
	let rec_id = inserted["changes"][0]["record"]["id"]
		.as_str()
		.unwrap()
		.to_owned();
	let rec_ver = inserted["changes"][0]["record"]["version"]
		.as_i64()
		.unwrap();
	assert_eq!(rec_ver, 1);

	let (is_err, updated_rec) = call_tool_json(
		&store,
		&token,
		&sid,
		"write_records",
		json!({
			"idempotency_key": "inc-update-1",
			"op": "update",
			"collection": "incidents",
			"id": rec_id,
			"expected_version": 1,
			"patch": { "status": "mitigated" },
		}),
	)
	.await;
	assert!(!is_err, "{updated_rec}");
	assert_eq!(updated_rec["changes"][0]["record"]["version"], 2);

	let (is_err, queried) = call_tool_json(
		&store,
		&token,
		&sid,
		"query_records",
		json!({ "collection": "incidents" }),
	)
	.await;
	assert!(!is_err, "{queried}");
	assert_eq!(queried["records"].as_array().unwrap().len(), 1);
	assert_eq!(queried["records"][0]["data"]["status"], "mitigated");

	// 3. Duties: draft_duty + list_duties + get_duty + stop_duty (and NO enable_duty).
	let (is_err, drafted) = call_tool_json(
		&store,
		&token,
		&sid,
		"draft_duty",
		json!({
			"definition": {
				"title": "Hourly check",
				"goal": "Check system status and report issues.",
				"trigger": {
					"trigger_kind": "workspace_event",
					"trigger_config": { "topic": "file.published" }
				},
				"connection_id": null,
				"poll_script_tool_id": null,
				"filter_script_tool_id": null,
				"coalesce_by_key": false,
				"roster": [{
					"agent": agent_ref,
					"count": 1,
					"auto_update": false
				}],
				"initial_participants": 1
			}
		}),
	)
	.await;
	assert!(!is_err, "{drafted}");
	assert_eq!(drafted["duty"]["status"], "draft");
	let duty_id = drafted["duty"]["id"].as_str().unwrap().to_owned();

	let (is_err, duties) = call_tool_json(&store, &token, &sid, "list_duties", json!({})).await;
	assert!(!is_err, "{duties}");
	assert_eq!(duties["duties"].as_array().unwrap().len(), 1);

	let (is_err, fetched_duty) = call_tool_json(
		&store,
		&token,
		&sid,
		"get_duty",
		json!({ "duty_id": duty_id }),
	)
	.await;
	assert!(!is_err, "{fetched_duty}");
	assert_eq!(fetched_duty["duty"]["status"], "draft");

	let (is_err, stopped_duty) = call_tool_json(
		&store,
		&token,
		&sid,
		"stop_duty",
		json!({ "duty_id": duty_id }),
	)
	.await;
	assert!(!is_err, "{stopped_duty}");
	assert_eq!(stopped_duty["duty"]["status"], "stopped");

	// `enable_duty` is NOT exposed.
	let (is_err, no_enable) = call_tool_json(
		&store,
		&token,
		&sid,
		"enable_duty",
		json!({ "duty_id": duty_id }),
	)
	.await;
	assert!(is_err);
	assert_eq!(no_enable["error"], "unknown_tool");
}
