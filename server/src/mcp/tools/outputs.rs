//! Output & Inspection tools: `list_artifacts`, `read_artifact`, `get_timeline`, `get_run_activity`, `get_usage`.

use super::{paginate_items, parse_offset, resolve_arg_workspace, slice_bytes_response};
use crate::{
	Store,
	identity::mcp_token::AuthenticatedMcpClient,
	mcp::auth::ToolError,
	models::{RunActivities, Tasks},
	tasks::{listed as listed_artifacts, read_version as read_artifact_version, step as step_json},
};
use aidash_application::OutsideTx;
use aidash_domain::{
	ArtifactVersionRef, RunActivityContent, TaskId, WorkspaceId,
	budgets::BudgetMonth,
	identity::Principal,
	ids::{ActivityId, ArtifactId},
	run_activity::{RunActivityDetail, SharedSource},
};
use reinhardt::db::orm::Model;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeSet;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListArtifactsArgs {
	workspace_id: Option<WorkspaceId>,
	task_id: TaskId,
	cursor: Option<String>,
	limit: Option<usize>,
}

pub async fn list_artifacts(
	store: &Store,
	outside: &mut OutsideTx,
	client: &AuthenticatedMcpClient,
	args: Value,
) -> Result<Value, ToolError> {
	let input: ListArtifactsArgs = serde_json::from_value(args)?;
	let ws = resolve_arg_workspace(store, outside, client, input.workspace_id).await?;
	let person = client.identity_id;
	let task_id = input.task_id;
	let (items, deliverable) = store
		.read_task(outside, ws.workspace.id, task_id, move |state, _| {
			state.access(person)?;
			let task = state.task(task_id)?;
			let deliverable_refs: BTreeSet<ArtifactVersionRef> = task
				.task
				.deliverable_candidate_id
				.and_then(|cid| task.candidates.iter().find(|c| c.id == cid))
				.map(|c| c.artifact_versions.iter().copied().collect())
				.unwrap_or_default();
			let deliverable_candidate = task
				.task
				.deliverable_candidate_id
				.and_then(|cid| task.candidates.iter().find(|c| c.id == cid))
				.map(|c| {
					json!({
						"candidate_id": c.id,
						"answer_text": c.answer_text,
						"artifact_versions": c.artifact_versions,
					})
				});
			let list = listed_artifacts(task)
				.into_iter()
				.map(|mut item| {
					let is_deliverable = serde_json::from_value::<ArtifactId>(item["id"].clone())
						.ok()
						.zip(item["version"].as_i64().map(|v| v as i32))
						.is_some_and(|(artifact_id, version)| {
							deliverable_refs.contains(&ArtifactVersionRef {
								artifact_id,
								version,
							})
						});
					item["is_deliverable"] = json!(is_deliverable);
					item
				})
				.collect::<Vec<_>>();
			Ok((list, deliverable_candidate))
		})
		.await?;
	let mut extra = serde_json::Map::new();
	extra.insert("workspace_id".into(), json!(ws.workspace.id));
	extra.insert("task_id".into(), json!(task_id));
	if let Some(deliverable) = deliverable {
		extra.insert("deliverable".into(), deliverable);
	}
	paginate_items(
		"artifacts",
		items,
		input.cursor.as_deref(),
		input.limit,
		extra,
	)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadArtifactArgs {
	workspace_id: Option<WorkspaceId>,
	artifact_id: ArtifactId,
	version: i32,
	offset: Option<usize>,
	cursor: Option<String>,
	max_bytes: Option<usize>,
}

pub async fn read_artifact(
	store: &Store,
	outside: &mut OutsideTx,
	client: &AuthenticatedMcpClient,
	args: Value,
) -> Result<Value, ToolError> {
	let input: ReadArtifactArgs = serde_json::from_value(args)?;
	if input.version <= 0 {
		return Err(ToolError::new(
			"invalid_input",
			"Artifact version must be a positive integer.",
		));
	}
	let offset = parse_offset(input.offset, input.cursor.as_deref())?;
	let ws = resolve_arg_workspace(store, outside, client, input.workspace_id).await?;
	let reference = ArtifactVersionRef {
		artifact_id: input.artifact_id,
		version: input.version,
	};
	let (artifact, bytes) = read_artifact_version(
		store,
		outside,
		ws.workspace.id,
		Principal::Person(client.identity_id),
		reference,
	)
	.await?;
	let mut meta = serde_json::Map::new();
	meta.insert("workspace_id".into(), json!(ws.workspace.id));
	meta.insert("task_id".into(), json!(artifact.task_id));
	meta.insert("artifact_id".into(), json!(artifact.id));
	meta.insert("version".into(), json!(artifact.version));
	meta.insert("name".into(), json!(artifact.name));
	meta.insert("media_type".into(), json!(artifact.media_type));
	meta.insert("sha256".into(), json!(artifact.sha256));
	slice_bytes_response(&bytes, offset, input.max_bytes, meta)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GetTimelineArgs {
	workspace_id: Option<WorkspaceId>,
	task_id: TaskId,
	cursor: Option<String>,
	limit: Option<usize>,
}

pub async fn get_timeline(
	store: &Store,
	outside: &mut OutsideTx,
	client: &AuthenticatedMcpClient,
	args: Value,
) -> Result<Value, ToolError> {
	let input: GetTimelineArgs = serde_json::from_value(args)?;
	let ws = resolve_arg_workspace(store, outside, client, input.workspace_id).await?;
	let person = client.identity_id;
	let task_id = input.task_id;
	let ws_id = ws.workspace.id;
	let (summary, entries) = store
		.look(outside, ws_id, async |tx, _| {
			let (state, _) = crate::store::load_to_read(tx, ws_id).await?;
			state.access(person)?;
			let task = state.task(task_id)?;
			let steps = RunActivities::objects()
				.filter(RunActivities::field_workspace_id().eq(ws_id.get()))
				.filter(RunActivities::field_task_id().eq(task_id.get()))
				.order_by(&["started_at", "id"])
				.all_with_executor(tx)
				.await?;
			let mut entries: Vec<(chrono::DateTime<chrono::Utc>, Value)> = Vec::new();
			for row in &steps {
				entries.push((
					row.started_at,
					json!({
						"entry_kind": "activity",
						"activity": step_json(row),
					}),
				));
			}
			for m in &task.messages {
				entries.push((
					m.created_at,
					json!({
						"entry_kind": "message",
						"id": m.id,
						"author": m.author,
						"board_kind": m.board_kind,
						"body": super::truncate_utf8(&m.body, 512),
						"mcp_client": m.mcp_client,
						"created_at": m.created_at,
					}),
				));
			}
			for c in &task.candidates {
				entries.push((
					c.created_at,
					json!({
						"entry_kind": "candidate",
						"id": c.id,
						"goal_revision": c.goal_revision,
						"status": c.status,
						"submitter_run_id": c.submitter_run_id,
						"created_at": c.created_at,
					}),
				));
			}
			for j in &task.judgments {
				entries.push((
					j.started_at,
					json!({
						"entry_kind": "judgment",
						"id": j.id,
						"candidate_id": j.candidate_id,
						"state": j.state,
						"verdict": j.verdict,
						"started_at": j.started_at,
						"settled_at": j.settled_at,
					}),
				));
			}
			entries.sort_by_key(|(at, _)| *at);
			let summary = json!({
				"id": task.task.id,
				"title": task.task.title,
				"status": task.task.status,
				"current_goal_revision": task.task.current_goal_revision,
				"deliverable_candidate_id": task.task.deliverable_candidate_id,
				"run_count": task.runs.len(),
				"artifact_count": listed_artifacts(task).len(),
				"claim_count": task.claims.len(),
			});
			Ok((
				summary,
				entries.into_iter().map(|(_, v)| v).collect::<Vec<_>>(),
			))
		})
		.await?;
	let mut extra = serde_json::Map::new();
	extra.insert("workspace_id".into(), json!(ws_id));
	extra.insert("task".into(), summary);
	paginate_items(
		"entries",
		entries,
		input.cursor.as_deref(),
		input.limit,
		extra,
	)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GetRunActivityArgs {
	workspace_id: Option<WorkspaceId>,
	task_id: TaskId,
	activity_id: ActivityId,
	offset: Option<usize>,
	cursor: Option<String>,
	max_bytes: Option<usize>,
}

pub async fn get_run_activity(
	store: &Store,
	outside: &mut OutsideTx,
	client: &AuthenticatedMcpClient,
	args: Value,
) -> Result<Value, ToolError> {
	let input: GetRunActivityArgs = serde_json::from_value(args)?;
	let offset = parse_offset(input.offset, input.cursor.as_deref())?;
	let ws = resolve_arg_workspace(store, outside, client, input.workspace_id).await?;
	let person = client.identity_id;
	let ws_id = ws.workspace.id;
	let task_id = input.task_id;
	let activity_id = input.activity_id;

	let found = store
		.workspace_tx(outside, ws_id, async |tx| {
			let step = RunActivities::objects()
				.filter(RunActivities::field_workspace_id().eq(ws_id.get()))
				.filter(RunActivities::field_task_id().eq(task_id.get()))
				.filter(RunActivities::field_id().eq(activity_id.get()))
				.all_with_executor(tx)
				.await?
				.pop();
			let Some(step) = step else {
				return Ok(None);
			};
			let content = crate::tasks_db::content_of(tx, &step).await?;
			let ended_at = Tasks::objects()
				.filter(Tasks::field_workspace_id().eq(ws_id.get()))
				.filter(Tasks::field_id().eq(task_id.get()))
				.all_with_executor(tx)
				.await?
				.pop()
				.and_then(|row| row.ended_at);
			Ok(Some((step, content, ended_at)))
		})
		.await?;

	let (step_meta, detail) = store
		.read_workspace(outside, ws_id, move |state, now| {
			state.access(person)?;
			let state_of_task = state.task(task_id)?;
			let (step, content, ended_at) =
				found.ok_or_else(|| aidash_application::Error::NotFound("Run Activity".into()))?;
			let run = step.run_id.into();
			let mut is_withdrawn = false;
			for source in content.iter().flat_map(|c: &RunActivityContent| &c.sources) {
				is_withdrawn |= state.is_taken_back(state_of_task, run, *source)? != Some(false);
			}
			let named = step.payload.as_object().map(SharedSource::named_in);
			for source in named.unwrap_or_default() {
				is_withdrawn |= state.is_taken_back(state_of_task, run, source)? == Some(true);
			}
			let had_text = step.payload["has_content"] == true;
			let detail = RunActivityDetail::read(
				(activity_id, run),
				content,
				had_text,
				is_withdrawn,
				ended_at,
				now,
			);
			Ok((step_json(&step), detail))
		})
		.await?;

	let serialized_detail = serde_json::to_vec(&detail)?;
	let mut meta = serde_json::Map::new();
	meta.insert("workspace_id".into(), json!(ws_id));
	meta.insert("task_id".into(), json!(task_id));
	meta.insert("activity".into(), step_meta);
	meta.insert("state".into(), json!(detail.state));
	slice_bytes_response(&serialized_detail, offset, input.max_bytes, meta)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GetUsageArgs {
	workspace_id: Option<WorkspaceId>,
	task_id: Option<TaskId>,
}

pub async fn get_usage(
	store: &Store,
	outside: &mut OutsideTx,
	client: &AuthenticatedMcpClient,
	args: Value,
) -> Result<Value, ToolError> {
	let input: GetUsageArgs = serde_json::from_value(args)?;
	let ws = resolve_arg_workspace(store, outside, client, input.workspace_id).await?;
	let person = client.identity_id;
	let task_id = input.task_id;
	let result = store
		.read_workspace(outside, ws.workspace.id, move |state, now| {
			state.access(person)?;
			let month = BudgetMonth::of(now);
			let workspace_spending = state.spending(now);
			if let Some(tid) = task_id {
				let task = &state.task(tid)?.task;
				Ok(json!({
					"workspace_id": state.workspace.id,
					"month": month,
					"workspace": workspace_spending,
					"task": {
						"task_id": task.id,
						"title": task.title,
						"spending": state.task_spending(tid),
					}
				}))
			} else {
				let mut tasks: Vec<_> = state
					.tasks
					.values()
					.map(|t| {
						json!({
							"task_id": t.task.id,
							"title": t.task.title,
							"spending": state.task_spending(t.task.id),
						})
					})
					.collect();
				tasks.truncate(super::MAX_PAGE_SIZE);
				Ok(json!({
					"workspace_id": state.workspace.id,
					"month": month,
					"workspace": workspace_spending,
					"tasks": tasks,
				}))
			}
		})
		.await?;
	Ok(result)
}
