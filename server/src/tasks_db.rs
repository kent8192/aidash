use crate::{Error, Result, models::*};
use aidash_application::coordination::{TaskState, WorkspaceState};
use aidash_domain::{
	RunId, Task, TaskId, WorkClaim,
	task::{Goal, GoalText},
};
use chrono::{DateTime, Utc};
use reinhardt::db::orm::{AtomicTransaction, Model};
use std::collections::BTreeMap;
use uuid::Uuid;

macro_rules! task_rows {
	($model:ident, $field:ident, $tx:expr, $ws:expr, $only:expr) => {{
		let mut rows = $model::objects().filter($model::field_workspace_id().eq($ws));
		if let Some(id) = $only {
			rows = rows.filter($model::$field().eq(id.get()));
		}
		rows.all_with_executor($tx).await?
	}};
}

mod discussion;
mod effects;
mod judgment;
mod runs;
pub(crate) mod signals;
mod steps;
pub(crate) mod stream;
pub(crate) use runs::{last_change, past, run_from_row};
pub(crate) use steps::content_of;

#[cfg(test)]
mod tests;

/// Whether to read what each Run said to its model so far, which can be megabytes.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Conversations {
	Loaded,
	LeftOut,
}

type Tx = AtomicTransaction;
type Time = DateTime<Utc>;

/// Row identity and timestamps that have no role in the application state.
#[derive(Default)]
pub(crate) struct Metadata {
	run_times: BTreeMap<RunId, (Time, Time)>,
	help_ids: BTreeMap<TaskId, Vec<Uuid>>,
	ended: BTreeMap<TaskId, Time>,
	stream: BTreeMap<TaskId, i64>,
	past_claims: BTreeMap<RunId, Vec<WorkClaim>>,
	/// The limits of new Tasks whose Duty has one of its own.
	pub(crate) concurrency: BTreeMap<TaskId, u16>,
	/// Atomic post-lease Execution Pod updates prepared for this transaction (ADR 0295).
	pub(crate) pod_updates: BTreeMap<RunId, aidash_domain::RunPod>,
}

fn inconsistent() -> Error {
	Error::Internal("Inconsistent saved Task state".into())
}

fn number<T: TryFrom<U>, U>(n: U) -> Result<T> {
	n.try_into()
		.map_err(|_| Error::Invalid("Value outside the supported range".into()))
}

pub(crate) fn decode_provenance(
	client_id: Option<String>,
	client_name: Option<String>,
	answer_source: Option<String>,
) -> Result<Option<aidash_domain::McpClientProvenance>> {
	match (client_id, client_name) {
		(None, None) if answer_source.is_none() => Ok(None),
		(Some(client_id), Some(client_name)) => Ok(Some(aidash_domain::McpClientProvenance {
			client_id,
			client_name,
			answer_source: answer_source.map(|s| s.parse()).transpose()?,
		})),
		_ => Err(inconsistent()),
	}
}

pub(crate) fn insert_task(state: &mut WorkspaceState, row: Tasks) -> Result<()> {
	let id = TaskId::from(row.id);
	let mcp_client = decode_provenance(row.mcp_client_id, row.mcp_client_name, None)?;
	let task = Task {
		id,
		workspace_id: row.workspace_id.into(),
		requester_identity_id: row.requester_identity_id.into(),
		title: row.title,
		status: row.status.parse()?,
		current_goal_revision: row.current_goal_revision.try_into()?,
		initial_participants: number(row.initial_participants)?,
		max_concurrency: number(row.max_concurrency)?,
		max_judgment_attempts: number(row.max_judgment_attempts)?,
		started_judgment_attempts: number(row.started_judgment_attempts)?,
		max_all_retired_review_rounds: number(row.max_all_retired_review_rounds)?,
		all_retired_review_rounds: number(row.all_retired_review_rounds)?,
		deliverable_candidate_id: row.deliverable_candidate_id.map(Into::into),
		duty_event_id: row.duty_event_id.map(Into::into),
		mcp_client,
		created_at: row.created_at,
		updated_at: row.updated_at,
	};
	state.tasks.insert(
		id,
		TaskState {
			task,
			goals: Vec::new(),
			agents: Vec::new(),
			available: Default::default(),
			specialists: BTreeMap::new(),
			runs: BTreeMap::new(),
			contexts: Default::default(),
			inboxes: BTreeMap::new(),
			wait_keys: BTreeMap::new(),
			wait_inputs: BTreeMap::new(),
			retry_waits: BTreeMap::new(),
			operation_waits: BTreeMap::new(),
			released_waits: Default::default(),
			grants: Vec::new(),
			help: Vec::new(),
			claims: Vec::new(),
			renewals: Vec::new(),
			operations: Vec::new(),
			consents: Vec::new(),
			messages: Vec::new(),
			artifacts: Vec::new(),
			withdrawn: Default::default(),
			candidates: Vec::new(),
			judgments: Vec::new(),
			duty_input: None,
			delivered_at: row.outcome_delivered_at,
			dreaming_pending: false,
			discovery: Default::default(),
			activities: Vec::new(),
			activity_contents: Vec::new(),
			package_events: Vec::new(),
			counted_calls: Vec::new(),
			counted_replies: Vec::new(),
			run_phase_changed_at: BTreeMap::new(),
			pod_leaves: BTreeMap::new(),
		},
	);
	Ok(())
}

pub(crate) async fn load(
	tx: &mut Tx,
	state: &mut WorkspaceState,
	only: Option<TaskId>,
	conversations: Conversations,
) -> Result<Metadata> {
	let ws = state.workspace.id.get();
	let mut metadata = Metadata::default();
	for row in task_rows!(Tasks, field_id, tx, ws, only) {
		let id = TaskId::from(row.id);
		if let Some(ended) = row.ended_at {
			metadata.ended.insert(id, ended);
		}
		metadata.stream.insert(id, row.stream_seq);
		insert_task(state, row)?;
	}
	if state.tasks.is_empty() {
		return Ok(metadata);
	}
	let mut goals = task_rows!(TaskGoalRevisions, field_task_id, tx, ws, only);
	goals.sort_unstable_by_key(|g| g.goal_revision);
	for row in goals {
		state.task_mut(row.task_id.into())?.goals.push(Goal {
			workspace_id: row.workspace_id.into(),
			task_id: row.task_id.into(),
			revision: row.goal_revision.try_into()?,
			text: GoalText::parse(row.goal)?,
			agreed_by: row.approved_by.into(),
			created_at: row.created_at,
		});
	}
	runs::load(tx, state, &mut metadata, only, conversations).await?;
	if conversations == Conversations::LeftOut {
		state.leave_out_conversations();
	}
	discussion::load(tx, state, only).await?;
	judgment::load(tx, state, only).await?;
	effects::load(tx, state, only).await?;
	Ok(metadata)
}

fn task_row(s: &TaskState, metadata: &Metadata) -> Result<Tasks> {
	let task = &s.task;
	Ok(Tasks {
		stream_seq: metadata.stream.get(&task.id).copied().unwrap_or_default(),
		id: task.id.get(),
		workspace_id: task.workspace_id.get(),
		requester_identity_id: task.requester_identity_id.get(),
		title: task.title.clone(),
		status: task.status.to_string(),
		current_goal_revision: task.current_goal_revision.get(),
		initial_participants: task.initial_participants.into(),
		max_concurrency: metadata
			.concurrency
			.get(&task.id)
			.copied()
			.unwrap_or(task.max_concurrency)
			.into(),
		max_judgment_attempts: number(task.max_judgment_attempts)?,
		started_judgment_attempts: number(task.started_judgment_attempts)?,
		max_all_retired_review_rounds: number(task.max_all_retired_review_rounds)?,
		all_retired_review_rounds: number(task.all_retired_review_rounds)?,
		deliverable_candidate_id: task.deliverable_candidate_id.map(Into::into),
		duty_event_id: task.duty_event_id.map(Into::into),
		mcp_client_id: task.mcp_client.as_ref().map(|c| c.client_id.clone()),
		mcp_client_name: task.mcp_client.as_ref().map(|c| c.client_name.clone()),
		created_at: task.created_at,
		updated_at: task.updated_at,
		ended_at: (!task.status.is_open()).then(|| {
			metadata
				.ended
				.get(&task.id)
				.copied()
				.unwrap_or(task.updated_at)
		}),
		outcome_delivered_at: s.delivered_at,
	})
}

/// The grants that another one replaced. A claim has one row, which only tells the latest.
fn superseded(old: Option<&TaskState>, s: &TaskState) -> Vec<WorkClaim> {
	old.map_or(&[][..], |old| &old.claims)
		.iter()
		.zip(&s.claims)
		.filter(|(prior, claim)| prior.claim_generation != claim.claim_generation)
		.map(|(prior, _)| WorkClaim {
			waiting_run_ids: Vec::new(),
			..prior.clone()
		})
		.collect()
}

pub(crate) async fn save(
	tx: &mut Tx,
	before: &WorkspaceState,
	state: &WorkspaceState,
	mut metadata: Metadata,
	now: Time,
) -> Result<()> {
	for (id, s) in &state.tasks {
		let old = before.tasks.get(id);
		if old.is_none() {
			// The current Goal FK is deferred. A deliverable, on the other
			// hand, must already exist when it is named on the Task.
			let mut row = task_row(s, &metadata)?;
			if row.deliverable_candidate_id.take().is_some() {
				row.status = aidash_domain::TaskStatus::Active.to_string();
				row.ended_at = None;
				row.outcome_delivered_at = None;
			}
			row.add(tx).await?;
		}
		for goal in s.goals.iter().skip(old.map_or(0, |t| t.goals.len())) {
			TaskGoalRevisions {
				task_id: goal.task_id.get(),
				workspace_id: goal.workspace_id.get(),
				goal_revision: goal.revision.get(),
				goal: goal.text.as_str().into(),
				approved_by: goal.agreed_by.get(),
				created_at: goal.created_at,
			}
			.add(tx)
			.await?;
		}
		let superseded = superseded(old, s);
		for claim in &superseded {
			metadata
				.past_claims
				.entry(claim.holder_run_id)
				.or_default()
				.push(claim.clone());
		}
		runs::save(tx, old, s, &superseded, &metadata, now).await?;
		discussion::save(tx, old, s, now).await?;
		judgment::save(tx, old, s, now).await?;
		if old.is_some_and(|prev| prev.task != s.task || prev.delivered_at != s.delivered_at)
			|| (old.is_none() && s.task.deliverable_candidate_id.is_some())
		{
			task_row(s, &metadata)?.put(tx).await?;
		}
	}
	steps::forget_deleted_files(tx, before, state).await?;
	effects::save(tx, before, state, now).await?;
	Ok(())
}
