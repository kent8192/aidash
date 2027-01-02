//! Duty tools: `list_duties`, `get_duty`, `draft_duty`, `stop_duty`.
//! Explicitly excludes `enable`, `takeover`, and `advance-consents` (dashboard-only under ADR 0297).

use super::{paginate_items, resolve_arg_workspace};
use crate::{Store, identity::mcp_token::AuthenticatedMcpClient, mcp::auth::ToolError};
use aidash_application::{OutsideTx, coordination::WorkspaceState, ports::WorkspaceRepository};
use aidash_domain::{WorkspaceId, duties::Definition, identity::Principal, ids::DutyId};
use serde::Deserialize;
use serde_json::{Value, json};

fn duty_summary(state: &WorkspaceState, id: DutyId) -> Result<Value, aidash_application::Error> {
	let duty = state
		.duties
		.duties
		.get(&id)
		.ok_or_else(|| aidash_application::Error::NotFound("Duty".into()))?;
	let recent_events: Vec<Value> = state
		.duties
		.events
		.iter()
		.rev()
		.filter(|e| e.duty_id == id)
		.take(10)
		.map(|e| {
			json!({
				"id": e.id,
				"external_event_key": e.external_event_key,
				"outcome": e.outcome,
				"reason": e.reason,
				"received_at": e.received_at,
			})
		})
		.collect();
	Ok(json!({
		"id": duty.id,
		"workspace_id": duty.workspace_id,
		"requester_identity_id": duty.requester_identity_id,
		"status": duty.status,
		"stop_reason": duty.stop_reason,
		"next_due_at": duty.next_due_at,
		"definition": duty.definition,
		"enabled_at": duty.enabled_at,
		"stopped_at": duty.stopped_at,
		"created_at": duty.created_at,
		"updated_at": duty.updated_at,
		"recent_events": recent_events,
	}))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListDutiesArgs {
	workspace_id: Option<WorkspaceId>,
	cursor: Option<String>,
	limit: Option<usize>,
}

pub async fn list_duties(
	store: &Store,
	outside: &mut OutsideTx,
	client: &AuthenticatedMcpClient,
	args: Value,
) -> Result<Value, ToolError> {
	let input: ListDutiesArgs = serde_json::from_value(args)?;
	let ws = resolve_arg_workspace(store, outside, client, input.workspace_id).await?;
	let person = client.identity_id;
	let duties = store
		.read_workspace(outside, ws.workspace.id, move |state, _| {
			state.access(person)?;
			let mut list: Vec<_> = state.duties.duties.values().collect();
			list.sort_by_key(|d| (std::cmp::Reverse(d.updated_at), d.id));
			list.into_iter()
				.map(|d| duty_summary(state, d.id))
				.collect::<aidash_application::Result<Vec<_>>>()
		})
		.await?;
	let mut extra = serde_json::Map::new();
	extra.insert("workspace_id".into(), json!(ws.workspace.id));
	paginate_items(
		"duties",
		duties,
		input.cursor.as_deref(),
		input.limit,
		extra,
	)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GetDutyArgs {
	workspace_id: Option<WorkspaceId>,
	duty_id: DutyId,
}

pub async fn get_duty(
	store: &Store,
	outside: &mut OutsideTx,
	client: &AuthenticatedMcpClient,
	args: Value,
) -> Result<Value, ToolError> {
	let input: GetDutyArgs = serde_json::from_value(args)?;
	let ws = resolve_arg_workspace(store, outside, client, input.workspace_id).await?;
	let person = client.identity_id;
	let duty_id = input.duty_id;
	let duty = store
		.read_workspace(outside, ws.workspace.id, move |state, _| {
			state.access(person)?;
			duty_summary(state, duty_id)
		})
		.await?;
	Ok(json!({
		"workspace_id": ws.workspace.id,
		"duty": duty,
	}))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DraftDutyArgs {
	workspace_id: Option<WorkspaceId>,
	definition: Definition,
}

pub async fn draft_duty(
	store: &Store,
	outside: &mut OutsideTx,
	client: &AuthenticatedMcpClient,
	args: Value,
) -> Result<Value, ToolError> {
	let input: DraftDutyArgs = serde_json::from_value(args)?;
	let ws = resolve_arg_workspace(store, outside, client, input.workspace_id).await?;
	let person = client.identity_id;
	let definition = input.definition;
	let duty = store
		.transact(outside, ws.workspace.id, move |state, now| {
			state.access(person)?;
			let id = state.draft_duty(Principal::Person(person), definition, now)?;
			duty_summary(state, id)
		})
		.await?;
	Ok(json!({
		"workspace_id": ws.workspace.id,
		"duty": duty,
	}))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StopDutyArgs {
	workspace_id: Option<WorkspaceId>,
	duty_id: DutyId,
}

pub async fn stop_duty(
	store: &Store,
	outside: &mut OutsideTx,
	client: &AuthenticatedMcpClient,
	args: Value,
) -> Result<Value, ToolError> {
	let input: StopDutyArgs = serde_json::from_value(args)?;
	let ws = resolve_arg_workspace(store, outside, client, input.workspace_id).await?;
	let person = client.identity_id;
	let duty_id = input.duty_id;
	let duty = store
		.transact(outside, ws.workspace.id, move |state, now| {
			state.access(person)?;
			state.stop_duty(person, duty_id, now)?;
			duty_summary(state, duty_id)
		})
		.await?;
	Ok(json!({
		"workspace_id": ws.workspace.id,
		"duty": duty,
	}))
}
