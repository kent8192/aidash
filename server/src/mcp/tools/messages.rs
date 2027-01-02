//! Message & Board tools: `get_messages`, `post_message`.

use super::{paginate_items, resolve_arg_workspace};
use crate::{
	Store,
	identity::mcp_token::AuthenticatedMcpClient,
	mcp::auth::{ToolError, provenance},
};
use aidash_application::{OutsideTx, coordination::WorkspaceState};
use aidash_domain::{
	ArtifactVersionRef, BoardEntryKind, McpAnswerSource, NoticePriority, RunPhase, TaskId,
	WorkspaceId,
	ids::{IdentityId, MessageId, RunId},
	message::{Author, NewMessage},
};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GetMessagesArgs {
	workspace_id: Option<WorkspaceId>,
	task_id: TaskId,
	#[serde(default)]
	view: Option<String>,
	cursor: Option<String>,
	limit: Option<usize>,
}

pub async fn get_messages(
	store: &Store,
	outside: &mut OutsideTx,
	client: &AuthenticatedMcpClient,
	args: Value,
) -> Result<Value, ToolError> {
	let input: GetMessagesArgs = serde_json::from_value(args)?;
	let view = match input.view.as_deref().unwrap_or("thread") {
		"thread" => "thread",
		"board" => "board",
		other => {
			return Err(ToolError::new(
				"invalid_input",
				format!("Unknown view {other:?}; expected \"thread\" or \"board\"."),
			));
		}
	};
	let ws = resolve_arg_workspace(store, outside, client, input.workspace_id).await?;
	let person = client.identity_id;
	let task_id = input.task_id;
	let items = store
		.read_task(outside, ws.workspace.id, task_id, move |state, now| {
			state.access(person)?;
			let values = if view == "board" {
				state
					.board(person, task_id, now)?
					.into_iter()
					.map(|entry| json!(entry))
					.collect()
			} else {
				state
					.thread(person, task_id)?
					.iter()
					.map(|msg| json!(msg))
					.collect()
			};
			Ok(values)
		})
		.await?;
	let mut extra = serde_json::Map::new();
	extra.insert("workspace_id".into(), json!(ws.workspace.id));
	extra.insert("task_id".into(), json!(task_id));
	extra.insert("view".into(), json!(view));
	paginate_items(
		"messages",
		items,
		input.cursor.as_deref(),
		input.limit,
		extra,
	)
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct PostMessageArgs {
	workspace_id: Option<WorkspaceId>,
	task_id: TaskId,
	body: String,
	#[serde(default)]
	recipient_run_ids: Vec<RunId>,
	#[serde(default)]
	priority: NoticePriority,
	reason: Option<String>,
	reply_to_id: Option<MessageId>,
	board_kind: Option<BoardEntryKind>,
	#[serde(default)]
	artifact_refs: Vec<ArtifactVersionRef>,
}

/// Detect whether `reply_to_id` targets a Run currently waiting on `HumanQuestion`.
/// Returns `Ok(Some(run_id))` when authorized, `Err(Forbidden)` if targeting a waiting question
/// without requester/administrator authority, or `Ok(None)` for ordinary messages.
fn waiting_question_run(
	state: &WorkspaceState,
	person: IdentityId,
	task_id: TaskId,
	question_id: MessageId,
) -> aidash_application::Result<Option<RunId>> {
	let task = state.task(task_id)?;
	let Some(Author::Run(run_id)) = task
		.messages
		.iter()
		.find(|m| m.id == question_id && m.board_kind == Some(BoardEntryKind::Question))
		.map(|m| m.author)
	else {
		return Ok(None);
	};
	let is_waiting = task.wait_keys.get(&run_id) == Some(&question_id.to_string())
		&& task.run(run_id)?.phase == RunPhase::WaitingForHuman;
	if !is_waiting {
		return Ok(None);
	}
	state
		.access(person)?
		.require_requester_or_administrator(task.task.requester_identity_id)?;
	Ok(Some(run_id))
}

pub async fn post_message(
	store: &Store,
	outside: &mut OutsideTx,
	client: &AuthenticatedMcpClient,
	args: Value,
) -> Result<Value, ToolError> {
	let input: PostMessageArgs = serde_json::from_value(args)?;
	let ws = resolve_arg_workspace(store, outside, client, input.workspace_id).await?;
	let person = client.identity_id;
	let task_id = input.task_id;
	let client_clone = client.clone();
	let message = store
		.transact_task(outside, ws.workspace.id, task_id, move |state, now| {
			state.access(person)?;
			let task_row = &state.task(task_id)?.task;
			if !task_row.status.is_open() {
				return Err(aidash_application::Error::Conflict(
					"Task has ended; closed Tasks cannot be reopened or receive new Messages."
						.into(),
				));
			}
			let waiting_run = match input.reply_to_id {
				Some(question_id) => waiting_question_run(state, person, task_id, question_id)?,
				None => None,
			};
			let new_msg = NewMessage {
				id: Uuid::new_v4().into(),
				recipient_run_ids: input.recipient_run_ids.clone(),
				priority: input.priority,
				reason: input.reason.clone(),
				task_seq: 0,
				reply_to: input.reply_to_id,
				board_kind: input.board_kind,
				body: input.body.clone(),
				artifact_refs: input.artifact_refs.clone(),
			};
			let mut posted = state.post_person(person, task_id, new_msg, now)?;
			let stamp = provenance(
				&client_clone,
				waiting_run.map(|_| McpAnswerSource::ModelTool),
			);
			if let Some(stored) = state
				.task_mut(task_id)?
				.messages
				.iter_mut()
				.rev()
				.find(|m| m.id == posted.id)
			{
				stored.mcp_client = Some(stamp.clone());
			}
			posted.mcp_client = Some(stamp);
			if let Some(run_id) = waiting_run {
				state.answer_run(task_id, run_id, person, json!(posted.body), now)?;
			}
			Ok(posted)
		})
		.await?;
	Ok(json!({
		"workspace_id": ws.workspace.id,
		"task_id": task_id,
		"message": message,
	}))
}
