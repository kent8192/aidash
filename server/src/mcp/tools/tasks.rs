use super::{
	MAX_WAIT_SECONDS, paginate_items, prompts::collect_pending_in_workspace, resolve_arg_workspace,
};
use crate::{
	Store,
	identity::mcp_token::AuthenticatedMcpClient,
	mcp::{
		auth::{ToolError, person_display_name, provenance},
		elicitation::ElicitPrompt,
	},
	models::{Messages, RunActivities, TaskStateEvents, Tasks},
	tasks::listed as listed_artifacts,
};
use aidash_application::{OutsideTx, coordination::WorkspaceState, ports::WorkspaceRepository};
use aidash_domain::{
	TaskId, TaskStatus, WorkspaceId,
	ids::{FileId, GoalRevision, IdentityId, RunId},
	task::{AgentRef, GoalText, MoreRoom, NewTask, TaskLimits, specialist::BaseImage},
};
use chrono::{DateTime, Utc};
use reinhardt::db::orm::Model;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
	collections::BTreeSet,
	time::{Duration, Instant},
};
use uuid::Uuid;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListTasksArgs {
	workspace_id: Option<WorkspaceId>,
	status: Option<String>,
	cursor: Option<String>,
	limit: Option<usize>,
}

pub async fn list_tasks(
	store: &Store,
	outside: &mut OutsideTx,
	client: &AuthenticatedMcpClient,
	args: Value,
) -> Result<Value, ToolError> {
	let input: ListTasksArgs = serde_json::from_value(args)?;
	let status_filter: Option<TaskStatus> = input
		.status
		.as_deref()
		.map(str::parse)
		.transpose()
		.map_err(|_| ToolError::new("invalid_input", "Invalid Task status filter."))?;
	let ws = resolve_arg_workspace(store, outside, client, input.workspace_id).await?;
	let person = client.identity_id;
	let tasks = store
		.read_workspace(outside, ws.workspace.id, move |state, _| {
			state.access(person)?;
			let mut list: Vec<_> = state
				.tasks
				.values()
				.map(|s| &s.task)
				.filter(|t| status_filter.is_none_or(|s| t.status == s))
				.collect();
			list.sort_unstable_by_key(|t| std::cmp::Reverse((t.created_at, t.id)));
			Ok(list.into_iter().map(|t| json!(t)).collect::<Vec<_>>())
		})
		.await?;
	let mut extra = serde_json::Map::new();
	extra.insert("workspace_id".into(), json!(ws.workspace.id));
	paginate_items("tasks", tasks, input.cursor.as_deref(), input.limit, extra)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GetTaskArgs {
	workspace_id: Option<WorkspaceId>,
	task_id: TaskId,
}

pub async fn get_task(
	store: &Store,
	outside: &mut OutsideTx,
	client: &AuthenticatedMcpClient,
	args: Value,
) -> Result<Value, ToolError> {
	let input: GetTaskArgs = serde_json::from_value(args)?;
	let ws = resolve_arg_workspace(store, outside, client, input.workspace_id).await?;
	let person = client.identity_id;
	let ws_id = ws.workspace.id;
	let task_id = input.task_id;
	let detail = store
		.look(outside, ws_id, async |tx, now| {
			let (state, _) = crate::store::load_to_read(tx, ws_id).await?;
			state.access(person)?;
			let task = state.task(task_id)?;
			let waits = state.wait_details(task_id, now)?;
			let runs: Vec<Value> = task
				.runs
				.values()
				.map(|run| {
					json!({
						"id": run.id,
						"role_kind": run.role_kind,
						"agent": run.agent(),
						"phase": run.phase,
						"wait_reason": run.wait_reason,
						"wait_detail": waits.get(&run.id),
						"engine_kind": state.harness_kind(run).unwrap_or(aidash_domain::HarnessKind::InternalModel),
					})
				})
				.collect();
			let deliverable = task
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
			let stream_seq = current_task_stream_seq(tx, ws_id, task_id).await?;
			Ok(json!({
				"workspace_id": ws_id,
				"task": task.task,
				"goals": task.goals,
				"runs": runs,
				"deliverable": deliverable,
				"artifact_count": listed_artifacts(task).len(),
				"stream_seq": stream_seq,
			}))
		})
		.await?;
	Ok(detail)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StartTaskArgs {
	pub workspace_id: Option<WorkspaceId>,
	pub request: GoalText,
	pub title: Option<String>,
	pub agents: Option<Vec<AgentRef>>,
	#[serde(default)]
	pub input_file_ids: Vec<FileId>,
	#[serde(default)]
	pub case_keys: BTreeSet<String>,
	#[serde(flatten)]
	pub limits: TaskLimits,
	pub base_image: Option<BaseImage>,
}

fn start_in_state(
	state: &mut WorkspaceState,
	person: IdentityId,
	client: &AuthenticatedMcpClient,
	request: StartTaskArgs,
	now: DateTime<Utc>,
) -> aidash_application::Result<aidash_domain::Task> {
	if request.case_keys.len() > 32
		|| request
			.case_keys
			.iter()
			.any(|k| k.trim().is_empty() || k.len() > 256 || k.chars().any(char::is_control))
	{
		return Err(aidash_application::Error::Invalid(
			"Invalid case keys".into(),
		));
	}
	let title = request.title.unwrap_or_else(|| {
		request
			.request
			.as_str()
			.split_whitespace()
			.collect::<Vec<_>>()
			.join(" ")
			.chars()
			.take(200)
			.collect()
	});
	let agents = request.agents.map_or_else(|| state.default_agents(), Ok)?;
	let mut files = Vec::new();
	for id in request.input_file_ids {
		let latest = state
			.files
			.versions
			.range((id, 1)..=(id, i32::MAX))
			.next_back()
			.ok_or_else(|| aidash_application::Error::NotFound("Workspace input".into()))?
			.1;
		let file = &state.file_version(person, id, latest.file.version)?.file;
		files.push(json!({"id": id, "version": file.version, "path": file.path}));
	}
	let id = state.start_task(
		NewTask {
			id: Uuid::new_v4().into(),
			workspace_id: state.workspace.id,
			requester: person,
			title,
			goal: request.request,
			limits: request.limits,
			duty_event_id: None,
		},
		&agents,
		now,
	)?;
	let task_state = state.task_mut(id)?;
	task_state.task.mcp_client = Some(provenance(client, None));
	task_state.available.base_image = request.base_image;
	task_state.discovery.cases = request.case_keys;
	if !files.is_empty() {
		task_state.duty_input = Some(json!({ "files": files }));
	}
	Ok(task_state.task.clone())
}

pub async fn start_task(
	store: &Store,
	outside: &mut OutsideTx,
	client: &AuthenticatedMcpClient,
	args: Value,
) -> Result<Value, ToolError> {
	let input: StartTaskArgs = serde_json::from_value(args)?;
	let ws = resolve_arg_workspace(store, outside, client, input.workspace_id).await?;
	let person = client.identity_id;
	let client_clone = client.clone();
	let started = store
		.transact(outside, ws.workspace.id, move |state, now| {
			state.access(person)?;
			start_in_state(state, person, &client_clone, input, now)
		})
		.await?;
	Ok(json!({
		"workspace_id": ws.workspace.id,
		"task": started,
	}))
}

pub async fn current_task_stream_seq(
	tx: &mut reinhardt::db::orm::AtomicTransaction,
	ws_id: WorkspaceId,
	task_id: TaskId,
) -> crate::Result<i64> {
	let task_seq = Tasks::objects()
		.filter(Tasks::field_workspace_id().eq(ws_id.get()))
		.filter(Tasks::field_id().eq(task_id.get()))
		.all_with_executor(tx)
		.await?
		.pop()
		.map_or(0, |r| r.stream_seq);
	let msg_seq = Messages::objects()
		.filter(Messages::field_workspace_id().eq(ws_id.get()))
		.filter(Messages::field_task_id().eq(task_id.get()))
		.order_by(&["-stream_seq"])
		.limit(1)
		.all_with_executor(tx)
		.await?
		.pop()
		.map_or(0, |r| r.stream_seq);
	let act_seq = RunActivities::objects()
		.filter(RunActivities::field_workspace_id().eq(ws_id.get()))
		.filter(RunActivities::field_task_id().eq(task_id.get()))
		.order_by(&["-stream_seq"])
		.limit(1)
		.all_with_executor(tx)
		.await?
		.pop()
		.map_or(0, |r| r.stream_seq);
	let state_seq = TaskStateEvents::objects()
		.filter(TaskStateEvents::field_workspace_id().eq(ws_id.get()))
		.filter(TaskStateEvents::field_task_id().eq(task_id.get()))
		.order_by(&["-stream_seq"])
		.limit(1)
		.all_with_executor(tx)
		.await?
		.pop()
		.map_or(0, |r| r.stream_seq);
	Ok(task_seq.max(msg_seq).max(act_seq).max(state_seq))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WaitTaskArgs {
	pub workspace_id: Option<WorkspaceId>,
	pub task_id: TaskId,
	pub cursor: Option<String>,
	pub timeout_seconds: Option<u64>,
}

pub fn parse_stream_cursor(cursor: Option<&str>) -> Result<Option<i64>, ToolError> {
	let Some(raw) = cursor.filter(|s| !s.trim().is_empty()) else {
		return Ok(None);
	};
	let digits = raw.strip_prefix("s.").unwrap_or(raw);
	let seq = digits
		.parse::<i64>()
		.ok()
		.filter(|n| *n >= 0)
		.ok_or_else(|| {
			ToolError::new("invalid_cursor", format!("Invalid stream cursor: {raw:?}"))
		})?;
	Ok(Some(seq))
}

pub struct WaitSnapshot {
	pub workspace_id: WorkspaceId,
	pub task_id: TaskId,
	pub status: TaskStatus,
	pub stream_seq: i64,
	pub message_count: usize,
	pub artifact_count: usize,
	pub pending_json: Vec<Value>,
	pub pending_elicit: Vec<ElicitPrompt>,
	pub new_messages: Vec<Value>,
	pub artifacts: Vec<Value>,
	pub deliverable: Option<Value>,
	pub task_json: Value,
}

impl WaitSnapshot {
	pub fn to_wait_result(&self, timed_out: bool, elicitation_outcome: Option<Value>) -> Value {
		let mut out = json!({
			"workspace_id": self.workspace_id,
			"task_id": self.task_id,
			"status": self.status,
			"ended": !self.status.is_open(),
			"timed_out": timed_out,
			"cursor": self.stream_seq.to_string(),
			"stream_seq": self.stream_seq,
			"task": self.task_json,
			"new_messages": self.new_messages,
			"artifacts": self.artifacts,
			"deliverable": self.deliverable,
			"pending": self.pending_json,
		});
		if let Some(outcome) = elicitation_outcome {
			out["elicitation_outcome"] = outcome;
		}
		out
	}

	pub fn changed_since(
		&self,
		baseline_seq: i64,
		baseline_msgs: usize,
		baseline_arts: usize,
	) -> bool {
		self.stream_seq > baseline_seq
			|| self.message_count > baseline_msgs
			|| self.artifact_count > baseline_arts
			|| !self.status.is_open()
			|| !self.pending_json.is_empty()
	}
}

pub async fn wait_snapshot(
	store: &Store,
	outside: &mut OutsideTx,
	client: &AuthenticatedMcpClient,
	workspace_id: Option<WorkspaceId>,
	task_id: TaskId,
	after_seq: Option<i64>,
) -> Result<WaitSnapshot, ToolError> {
	let ws = resolve_arg_workspace(store, outside, client, workspace_id).await?;
	let person = client.identity_id;
	let person_name = person_display_name(store, outside, person).await?;
	let ws_id = ws.workspace.id;
	let snapshot = store
		.look(outside, ws_id, async |tx, _| {
			let (state, _) = crate::store::load_to_read(tx, ws_id).await?;
			state.access(person)?;
			let task = state.task(task_id)?;
			let stream_seq = current_task_stream_seq(tx, ws_id, task_id).await?;
			let pending_pairs =
				collect_pending_in_workspace(&state, person, &person_name, Some(task_id))?;
			let (pending_json, pending_elicit): (Vec<Value>, Vec<ElicitPrompt>) =
				pending_pairs.into_iter().unzip();
			let new_messages = if let Some(since) = after_seq {
				Messages::objects()
					.filter(Messages::field_workspace_id().eq(ws_id.get()))
					.filter(Messages::field_task_id().eq(task_id.get()))
					.filter(Messages::field_stream_seq().gt(since))
					.order_by(&["stream_seq"])
					.limit(20)
					.all_with_executor(tx)
					.await?
					.into_iter()
					.map(|m| {
						json!({
							"id": m.id,
							"author_kind": m.author_kind,
							"author_id": m.author_id,
							"board_kind": m.board_kind,
							"body": m.body,
							"stream_seq": m.stream_seq,
							"created_at": m.created_at,
						})
					})
					.collect()
			} else {
				task.messages
					.iter()
					.rev()
					.take(5)
					.rev()
					.map(|m| json!(m))
					.collect()
			};
			let artifacts = listed_artifacts(task);
			let deliverable = task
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
			Ok(WaitSnapshot {
				workspace_id: ws_id,
				task_id,
				status: task.task.status,
				stream_seq,
				message_count: task.messages.len(),
				artifact_count: artifacts.len(),
				pending_json,
				pending_elicit,
				new_messages,
				artifacts,
				deliverable,
				task_json: json!(task.task),
			})
		})
		.await?;
	Ok(snapshot)
}

pub(crate) const NATS_FALLBACK_POLL: Duration = Duration::from_millis(500);

pub(crate) async fn wait_for_workspace_wake(
	wake_rx: &mut tokio::sync::broadcast::Receiver<Option<WorkspaceId>>,
	ws_id: WorkspaceId,
	fallback: Duration,
	deadline: Instant,
) {
	let now = Instant::now();
	if now >= deadline {
		return;
	}
	let until = tokio::time::Instant::from_std(deadline.min(now + fallback));
	while let Ok(recv) = tokio::time::timeout_at(until, wake_rx.recv()).await {
		match recv {
			Ok(None) => return,
			Ok(Some(woken)) if woken == ws_id => return,
			Ok(Some(_)) => continue,
			Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => return,
			Err(tokio::sync::broadcast::error::RecvError::Closed) => {
				tokio::time::sleep_until(until).await;
				return;
			}
		}
	}
}

pub async fn wait_task(
	store: &Store,
	outside: &mut OutsideTx,
	client: &AuthenticatedMcpClient,
	args: Value,
) -> Result<Value, ToolError> {
	let input: WaitTaskArgs = serde_json::from_value(args)?;
	let timeout_secs = input
		.timeout_seconds
		.unwrap_or(MAX_WAIT_SECONDS)
		.min(MAX_WAIT_SECONDS);
	let after_seq = parse_stream_cursor(input.cursor.as_deref())?;
	let deadline = Instant::now() + Duration::from_secs(timeout_secs);
	let mut wake_rx = store.task_wakes.subscribe();

	let initial = wait_snapshot(
		store,
		outside,
		client,
		input.workspace_id,
		input.task_id,
		after_seq,
	)
	.await?;
	let baseline_seq = after_seq.unwrap_or(initial.stream_seq);
	if initial.changed_since(baseline_seq, initial.message_count, initial.artifact_count)
		|| timeout_secs == 0
	{
		let timed_out =
			!initial.changed_since(baseline_seq, initial.message_count, initial.artifact_count);
		return Ok(initial.to_wait_result(timed_out, None));
	}

	let baseline_msgs = initial.message_count;
	let baseline_arts = initial.artifact_count;
	let mut latest = initial;
	loop {
		let now = Instant::now();
		if now >= deadline {
			return Ok(latest.to_wait_result(true, None));
		}
		wait_for_workspace_wake(
			&mut wake_rx,
			latest.workspace_id,
			NATS_FALLBACK_POLL,
			deadline,
		)
		.await;
		latest = wait_snapshot(
			store,
			outside,
			client,
			Some(latest.workspace_id),
			input.task_id,
			Some(baseline_seq),
		)
		.await?;
		if latest.changed_since(baseline_seq, baseline_msgs, baseline_arts) {
			return Ok(latest.to_wait_result(false, None));
		}
	}
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TaskIdArgs {
	workspace_id: Option<WorkspaceId>,
	task_id: TaskId,
}

pub async fn stop_task(
	store: &Store,
	outside: &mut OutsideTx,
	client: &AuthenticatedMcpClient,
	args: Value,
) -> Result<Value, ToolError> {
	let input: TaskIdArgs = serde_json::from_value(args)?;
	let ws = resolve_arg_workspace(store, outside, client, input.workspace_id).await?;
	let person = client.identity_id;
	let task_id = input.task_id;
	let stopped = store
		.for_control()
		.transact_task(outside, ws.workspace.id, task_id, move |state, now| {
			state.access(person)?;
			state.stop_task(task_id, person, now)?;
			Ok(state.task(task_id)?.task.clone())
		})
		.await?;
	Ok(json!({
		"workspace_id": ws.workspace.id,
		"task": stopped,
	}))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReviseGoalArgs {
	workspace_id: Option<WorkspaceId>,
	task_id: TaskId,
	text: GoalText,
	expected_revision: GoalRevision,
}

pub async fn revise_goal(
	store: &Store,
	outside: &mut OutsideTx,
	client: &AuthenticatedMcpClient,
	args: Value,
) -> Result<Value, ToolError> {
	let input: ReviseGoalArgs = serde_json::from_value(args)?;
	let ws = resolve_arg_workspace(store, outside, client, input.workspace_id).await?;
	let person = client.identity_id;
	let task_id = input.task_id;
	let expected = input.expected_revision;
	let text = input.text;
	let goal = store
		.transact_task(outside, ws.workspace.id, task_id, move |state, now| {
			state.access(person)?;
			state.revise_goal(task_id, person, expected, text.clone(), now)?;
			Ok(state.task(task_id)?.goals.last().cloned())
		})
		.await?;
	Ok(json!({
		"workspace_id": ws.workspace.id,
		"task_id": task_id,
		"goal": goal,
	}))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ContinueTaskArgs {
	workspace_id: Option<WorkspaceId>,
	task_id: TaskId,
	#[serde(default)]
	judgment_attempts: u32,
	#[serde(default)]
	review_rounds: u32,
}

pub async fn continue_task(
	store: &Store,
	outside: &mut OutsideTx,
	client: &AuthenticatedMcpClient,
	args: Value,
) -> Result<Value, ToolError> {
	let input: ContinueTaskArgs = serde_json::from_value(args)?;
	let ws = resolve_arg_workspace(store, outside, client, input.workspace_id).await?;
	let person = client.identity_id;
	let task_id = input.task_id;
	let allow = MoreRoom {
		judgment_attempts: input.judgment_attempts,
		review_rounds: input.review_rounds,
	};
	let task = store
		.transact_task(outside, ws.workspace.id, task_id, move |state, now| {
			state.access(person)?;
			state.continue_task(task_id, person, allow, now)?;
			Ok(state.task(task_id)?.task.clone())
		})
		.await?;
	Ok(json!({
		"workspace_id": ws.workspace.id,
		"task": task,
	}))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DecideTaskProposalArgs {
	workspace_id: Option<WorkspaceId>,
	task_id: TaskId,
	proposal_id: Uuid,
	#[serde(default)]
	decline: bool,
	title: Option<String>,
	request: Option<GoalText>,
	agents: Option<Vec<AgentRef>>,
	#[serde(default)]
	input_file_ids: Vec<FileId>,
	case_keys: Option<BTreeSet<String>>,
	initial_participants: Option<u16>,
	max_concurrency: Option<u16>,
	max_judgment_attempts: Option<u32>,
	max_all_retired_review_rounds: Option<u32>,
	base_image: Option<BaseImage>,
}

pub async fn decide_task_proposal(
	store: &Store,
	outside: &mut OutsideTx,
	client: &AuthenticatedMcpClient,
	args: Value,
) -> Result<Value, ToolError> {
	let input: DecideTaskProposalArgs = serde_json::from_value(args)?;
	let ws = resolve_arg_workspace(store, outside, client, input.workspace_id).await?;
	let person = client.identity_id;
	let origin_task_id = input.task_id;
	let proposal_id = input.proposal_id;
	let client_clone = client.clone();

	let outcome = store
		.transact(outside, ws.workspace.id, move |state, now| {
			state.access(person)?;
			let proposal = state
				.pending_task(person, origin_task_id, proposal_id)?
				.clone();
			let origin = state.task(origin_task_id)?;
			let origin_task = origin.task.clone();
			let origin_agents = origin.agents.clone();
			let origin_cases = origin.discovery.cases.clone();

			let (decision_record, response) = if input.decline {
				let decision = json!({ "decline": true });
				(
					decision,
					json!({
						"workspace_id": state.workspace.id,
						"proposal_id": proposal_id,
						"declined": true,
					}),
				)
			} else {
				let defaults = TaskLimits::default();
				let limits = TaskLimits {
					initial_participants: input
						.initial_participants
						.unwrap_or(origin_task.initial_participants.max(1)),
					max_concurrency: input
						.max_concurrency
						.unwrap_or(origin_task.max_concurrency.max(1)),
					max_judgment_attempts: input.max_judgment_attempts.unwrap_or(
						origin_task
							.max_judgment_attempts
							.max(defaults.max_judgment_attempts),
					),
					max_all_retired_review_rounds: input
						.max_all_retired_review_rounds
						.unwrap_or(origin_task.max_all_retired_review_rounds),
				};
				let start_args = StartTaskArgs {
					workspace_id: Some(state.workspace.id),
					request: input.request.unwrap_or(proposal.request),
					title: Some(input.title.unwrap_or(proposal.title)),
					agents: input
						.agents
						.or_else(|| (!origin_agents.is_empty()).then_some(origin_agents)),
					input_file_ids: input.input_file_ids,
					case_keys: input.case_keys.unwrap_or(origin_cases),
					limits,
					base_image: input.base_image,
				};
				let started = start_in_state(state, person, &client_clone, start_args, now)?;
				let decision = json!({ "accepted": true, "task": started.id });
				(
					decision,
					json!({
						"workspace_id": state.workspace.id,
						"proposal_id": proposal_id,
						"accepted": true,
						"task": started,
					}),
				)
			};
			if let Some(entry) = state
				.task_mut(origin_task_id)?
				.discovery
				.proposals
				.get_mut(&proposal_id)
			{
				entry.decision = Some(decision_record);
			}
			Ok(response)
		})
		.await?;
	Ok(outcome)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RunArgs {
	workspace_id: Option<WorkspaceId>,
	task_id: TaskId,
	run_id: RunId,
}

pub async fn stop_run(
	store: &Store,
	outside: &mut OutsideTx,
	client: &AuthenticatedMcpClient,
	args: Value,
) -> Result<Value, ToolError> {
	let input: RunArgs = serde_json::from_value(args)?;
	let ws = resolve_arg_workspace(store, outside, client, input.workspace_id).await?;
	let person = client.identity_id;
	let task_id = input.task_id;
	let run_id = input.run_id;
	let task = store
		.for_control()
		.transact_task(outside, ws.workspace.id, task_id, move |state, now| {
			state.access(person)?;
			state.stop_run(task_id, run_id, person, now)?;
			Ok(state.task(task_id)?.task.clone())
		})
		.await?;
	Ok(json!({
		"workspace_id": ws.workspace.id,
		"stopped_run_id": run_id,
		"task": task,
	}))
}

pub async fn redo_run(
	store: &Store,
	outside: &mut OutsideTx,
	client: &AuthenticatedMcpClient,
	args: Value,
) -> Result<Value, ToolError> {
	let input: RunArgs = serde_json::from_value(args)?;
	let ws = resolve_arg_workspace(store, outside, client, input.workspace_id).await?;
	let person = client.identity_id;
	let task_id = input.task_id;
	let run_id = input.run_id;
	let new_run_id = store
		.for_control()
		.transact_task(outside, ws.workspace.id, task_id, move |state, now| {
			state.access(person)?;
			state.redo_run(task_id, run_id, person, now)
		})
		.await?;
	Ok(json!({
		"workspace_id": ws.workspace.id,
		"task_id": task_id,
		"stopped_run_id": run_id,
		"new_run_id": new_run_id,
	}))
}
