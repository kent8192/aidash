//! What the Runs did, what went into it and came out of it (ADR 0291), and when they changed (ADR
//! 0293).
use super::*;
use aidash_domain::{
	RunActivity, RunActivityContent, TaskRun,
	run_activity::{RunActivityKind, SharedSource},
};
use reinhardt::db::orm::Model;
use serde_json::to_value;

fn activity_row(step: &RunActivity) -> Result<RunActivities> {
	Ok(RunActivities {
		stream_seq: 0,
		id: step.id.get(),
		workspace_id: step.workspace_id.get(),
		task_id: step.task_id.get(),
		run_id: step.run_id.get(),
		sequence: number(step.sequence)?,
		harness_kind: step.harness_kind.to_string(),
		activity_kind: step.activity_kind.to_string(),
		label: step.label.clone(),
		status: step.status.clone(),
		started_at: crate::database::postgres_timestamp(step.started_at),
		finished_at: step.finished_at.map(crate::database::postgres_timestamp),
		input_tokens: step.input_tokens.map(number).transpose()?,
		output_tokens: step.output_tokens.map(number).transpose()?,
		cost_nanocredits: step.cost_nanocredits,
		source_bytes_read: number(step.source_bytes_read)?,
		payload: to_value(&step.payload)?,
	})
}

fn content_row(content: &RunActivityContent) -> RunActivityContents {
	RunActivityContents {
		activity_id: content.activity_id.get(),
		workspace_id: content.workspace_id.get(),
		task_id: content.task_id.get(),
		run_id: content.run_id.get(),
		tool_call_id: content.tool_call_id.clone(),
		sources: content.sources.iter().map(ToString::to_string).collect(),
		input_text: content.input_text.clone(),
		diff_text: content.diff_text.clone(),
		output_text: content.output_text.clone(),
		input_truncated: content.input_truncated,
		diff_truncated: content.diff_truncated,
		output_truncated: content.output_truncated,
		confidential: content.is_confidential,
		created_at: crate::database::postgres_timestamp(content.created_at),
	}
}

fn content(row: RunActivityContents) -> Result<RunActivityContent> {
	Ok(RunActivityContent {
		activity_id: row.activity_id.into(),
		workspace_id: row.workspace_id.into(),
		task_id: row.task_id.into(),
		run_id: row.run_id.into(),
		tool_call_id: row.tool_call_id,
		is_update: false,
		is_confidential: row.confidential,
		sources: row
			.sources
			.iter()
			.map(|source| source.parse())
			.collect::<aidash_domain::Result<_>>()?,
		input_text: row.input_text,
		diff_text: row.diff_text,
		output_text: row.output_text,
		input_truncated: row.input_truncated,
		diff_truncated: row.diff_truncated,
		output_truncated: row.output_truncated,
		created_at: row.created_at,
	})
}

/// The texts of the latest call of `run` that its harness knows as `call`.
async fn of_call(
	tx: &mut Tx,
	workspace: Uuid,
	run: Uuid,
	call: &str,
) -> Result<Option<RunActivityContent>> {
	RunActivityContents::objects()
		.filter(RunActivityContents::field_workspace_id().eq(workspace))
		.filter(RunActivityContents::field_run_id().eq(run))
		.filter(RunActivityContents::field_tool_call_id().eq(Some(call.to_owned())))
		.order_by(&["-activity_id"])
		.limit(1)
		.all_with_executor(tx)
		.await?
		.pop()
		.map(content)
		.transpose()
}

/// The texts that belong to a step. Those of a later record of a call are kept with the call.
pub(crate) async fn content_of(
	tx: &mut Tx,
	step: &RunActivities,
) -> Result<Option<RunActivityContent>> {
	let own = RunActivityContents::objects()
		.filter(RunActivityContents::field_workspace_id().eq(step.workspace_id))
		.filter(RunActivityContents::field_activity_id().eq(step.id))
		.all_with_executor(tx)
		.await?
		.pop();
	if let Some(row) = own {
		return content(row).map(Some);
	}
	let is_update = step.activity_kind == RunActivityKind::ToolUpdate.as_str();
	match step.payload["toolCallId"].as_str().filter(|_| is_update) {
		Some(call) => of_call(tx, step.workspace_id, step.run_id, call).await,
		None => Ok(None),
	}
}

async fn keep(tx: &mut Tx, s: &TaskState, new: &RunActivityContent) -> Result<()> {
	if !new.is_update {
		return content_row(new).add(tx).await;
	}
	let known = match &new.tool_call_id {
		Some(call) => of_call(tx, new.workspace_id.get(), new.run_id.get(), call).await?,
		None => None,
	};
	let Some(mut call) = known else {
		// The call itself is gone, or was never told. Only a step that people see has a place for
		// the texts.
		let is_shown = s.activities.iter().any(|step| step.id == new.activity_id);
		if is_shown && new.has_text() {
			content_row(new).add(tx).await?;
		}
		return Ok(());
	};
	let had_text = call.has_text();
	call.absorb(new.clone());
	content_row(&call).put(tx).await?;
	if !had_text && call.has_text() {
		let step = RunActivities::objects()
			.filter(RunActivities::field_workspace_id().eq(call.workspace_id.get()))
			.filter(RunActivities::field_id().eq(call.activity_id.get()))
			.all_with_executor(tx)
			.await?
			.pop();
		if let Some(mut step) = step {
			step.payload["has_content"] = true.into();
			step.put(tx).await?;
		}
	}
	Ok(())
}

pub(super) async fn save(tx: &mut Tx, old: Option<&TaskState>, s: &TaskState) -> Result<()> {
	for step in &s.activities {
		activity_row(step)?.add(tx).await?;
	}
	for content in &s.activity_contents {
		keep(tx, s, content).await?;
	}
	for (run_id, change) in &s.package_events {
		let manager = change.manager.to_string();
		RunPackageEvents {
			id: Uuid::now_v7(),
			workspace_id: s.task.workspace_id.get(),
			task_id: s.task.id.get(),
			run_id: run_id.get(),
			change: change.change.to_string(),
			manager: manager.clone(),
			package_name: change.name.clone(),
			previous_version: change.previous.clone(),
			version: change.version.clone(),
			source: change.source.clone(),
			recorded_at: crate::database::postgres_timestamp(change.at),
			execution_generation: None,
			ecosystem: Some(manager),
			source_url: change.source.clone(),
			query_dropped: false,
			sha256: None,
			size_bytes: None,
			cache_hit: false,
			verified: false,
			decision: None,
			findings: serde_json::json!([]),
			operation_id: None,
		}
		.add(tx)
		.await?;
	}
	let withdrawn: Vec<_> = s
		.withdrawn
		.iter()
		.filter(|version| old.is_none_or(|old| !old.withdrawn.contains(version)))
		.map(|version| SharedSource::Artifact(*version))
		.collect();
	forget(tx, s.task.workspace_id.get(), &withdrawn, [s]).await
}

/// Forget the texts that came from the Files that people have just deleted, in every Task.
pub(super) async fn forget_deleted_files(
	tx: &mut Tx,
	before: &WorkspaceState,
	state: &WorkspaceState,
) -> Result<()> {
	let deleted: Vec<_> = state
		.files
		.versions
		.iter()
		.filter(|(id, version)| {
			version.file.deleted_at.is_some()
				&& before
					.files
					.versions
					.get(id)
					.is_none_or(|before| before.file.deleted_at.is_none())
		})
		.map(|((id, _), _)| SharedSource::File(*id))
		.collect();
	forget(tx, state.workspace.id.get(), &deleted, state.tasks.values()).await
}

/// Forget what names any of `sources`, and what a Run of `tasks` that has a copy of one made of its
/// copies.
async fn forget(
	tx: &mut Tx,
	workspace: Uuid,
	sources: &[SharedSource],
	tasks: impl IntoIterator<Item = &TaskState>,
) -> Result<()> {
	if sources.is_empty() {
		return Ok(());
	}
	RunActivityContents::objects()
		.filter(RunActivityContents::field_workspace_id().eq(workspace))
		.filter(RunActivityContents::field_sources().array_overlap(sources))
		.delete_with_conn(tx)
		.await?;
	for task in tasks {
		for run in task.who_took_in(sources)? {
			RunActivityContents::objects()
				.filter(RunActivityContents::field_workspace_id().eq(workspace))
				.filter(RunActivityContents::field_run_id().eq(run.get()))
				.filter(RunActivityContents::field_sources().array_overlap([SharedSource::TakenIn]))
				.delete_with_conn(tx)
				.await?;
		}
	}
	Ok(())
}

/// What the `Monitoring` screen tells apart in the past of a Run.
#[derive(PartialEq)]
struct Condition {
	phase: String,
	wait_reason: Option<String>,
	stalled: bool,
}

impl Condition {
	fn of(s: &TaskState, run: &TaskRun) -> Self {
		Self {
			phase: run.phase.to_string(),
			wait_reason: runs::wait_reason(s, run),
			stalled: run.stall_warned_at.is_some(),
		}
	}
}

/// Remember that `run` came into another condition. Its row holds only the present one.
pub(super) async fn note_condition(
	tx: &mut Tx,
	old: Option<&TaskState>,
	s: &TaskState,
	run: &TaskRun,
	now: Time,
) -> Result<()> {
	let before = old.and_then(|old| Some(Condition::of(old, old.runs.get(&run.id)?)));
	let condition = Condition::of(s, run);
	if before.as_ref() == Some(&condition) {
		return Ok(());
	}
	RunPhaseTransitions {
		id: Uuid::now_v7(),
		workspace_id: run.workspace_id.get(),
		task_id: run.task_id.get(),
		run_id: run.id.get(),
		phase: condition.phase,
		wait_reason: condition.wait_reason,
		stalled: condition.stalled,
		recorded_at: now,
	}
	.add(tx)
	.await
}
