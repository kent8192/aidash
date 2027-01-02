use super::*;
use crate::database::native::Row;
use aidash_application::coordination::CONVERSATION;
use aidash_domain::{
	RunInbox, RunPhase, TaskRun, WorkClaim,
	egress::EgressGrant,
	ids::{MessageId, NoticeId, OperationId},
	notice::{NoticeException, TurnNoticeBudget},
	peer_wait::{PeerWaitHistory, PeerWaitRegistration},
	task::{
		AgentRef,
		help::{HelpRequest, HelpStatus},
		specialist::{Specialist, TaskResources},
	},
};
use reinhardt::{
	db::{
		backends::TransactionExecutor,
		orm::{FieldAssignment, Model, QuerySet, execution::convert_values},
	},
	query::{Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder, Values},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, from_value, json, to_value};
use sha2::{Digest, Sha256};

/// What the Task's Agents may use, the Duty input and the open lesson are common across the Runs.
/// Store them once with the first Run, apart from the private harness payload.
#[derive(Serialize, Deserialize)]
struct Participation {
	agents: Vec<AgentRef>,
	available: TaskResources,
	#[serde(
		default,
		deserialize_with = "present",
		skip_serializing_if = "Option::is_none"
	)]
	duty_input: Option<Value>,
	#[serde(default)]
	dreaming_pending: bool,
	#[serde(default)]
	discovery: aidash_application::coordination::discovery::Discovery,
}

// An event with JSON input null is a delivery too.
fn present<'de, D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Option<Value>, D::Error> {
	Value::deserialize(d).map(Some)
}

#[derive(Serialize, Deserialize, Default)]
#[serde(default)]
struct Context {
	participation: Option<Participation>,
	#[serde(deserialize_with = "present", skip_serializing_if = "Option::is_none")]
	harness: Option<Value>,
	board_seen: Option<(Time, MessageId)>,
	#[serde(skip_serializing)]
	board_cursor: u64,
	inbox: Option<Position>,
	peer_wait: Option<PeerWaitRegistration>,
	peer_wait_history: PeerWaitHistory,
	retry_wait: Option<Time>,
	operation_wait: Option<OperationId>,
	#[serde(deserialize_with = "present", skip_serializing_if = "Option::is_none")]
	wait_input: Option<Value>,
	/// Exclusive work that this Run held before somebody else got it.
	#[serde(skip_serializing_if = "Vec::is_empty")]
	past_claims: Vec<WorkClaim>,
}

#[derive(Serialize, Deserialize, PartialEq)]
struct Position {
	joined_at_task_seq: u64,
	contiguous_task_seq: u64,
	open_question_summarized_seq: u64,
	exceptions: BTreeMap<u64, NoticeException>,
	last_urgent_sent_at: Option<Time>,
	turn_budget: Option<TurnNoticeBudget>,
	last_peer_interruption_at: Option<Time>,
	inference_completed_since_interruption: bool,
	interruptions: BTreeMap<NoticeId, Time>,
}

impl From<&RunInbox> for Position {
	fn from(i: &RunInbox) -> Self {
		Self {
			joined_at_task_seq: i.joined_at_task_seq,
			contiguous_task_seq: i.contiguous_task_seq,
			open_question_summarized_seq: i.open_question_summarized_seq,
			exceptions: i.exceptions.clone(),
			last_urgent_sent_at: i.last_urgent_sent_at,
			turn_budget: i.turn_budget.clone(),
			last_peer_interruption_at: i.last_peer_interruption_at,
			inference_completed_since_interruption: i.inference_completed_since_interruption,
			interruptions: i.interruptions.clone(),
		}
	}
}

/// What only the row of a Run knows: when it began and changed last, and the exclusive work that it
/// held before.
pub(crate) struct Past {
	pub(crate) run: Uuid,
	pub(crate) times: (Time, Time),
	pub(crate) claims: Vec<WorkClaim>,
}

pub(crate) async fn past(tx: &mut Tx, ws: Uuid, task: Uuid) -> Result<Vec<Past>> {
	// orm-query-exception: one key of a JSON column, whose rest can be megabytes.
	let (sql, args) = Query::select()
		.columns(["id", "created_at", "phase_changed_at"].map(Alias::new))
		.expr_as(
			Expr::cust("COALESCE(context_state->'past_claims', '[]'::jsonb)"),
			Alias::new("past_claims"),
		)
		.from(Alias::new("task_runs"))
		.and_where(Expr::col(Alias::new("workspace_id")).eq(Expr::value(ws)))
		.and_where(Expr::col(Alias::new("task_id")).eq(Expr::value(task)))
		.build(PostgresQueryBuilder);
	TransactionExecutor::fetch_all(tx, &sql, convert_values(args))
		.await?
		.into_iter()
		.map(|row| {
			let row = Row::from_backend(row);
			Ok(Past {
				run: row.try_get("id")?,
				times: (row.try_get("created_at")?, row.try_get("phase_changed_at")?),
				claims: row.try_get("past_claims")?,
			})
		})
		.collect()
}

/// When one of the Runs of a Task changed last. Every open page asks each second, and a whole row
/// brings the conversation of its Run.
pub(crate) async fn last_change(tx: &mut Tx, ws: Uuid, task: Uuid) -> Result<Option<Time>> {
	// orm-query-exception: an aggregate.
	let (sql, args) = Query::select()
		.expr_as(Expr::cust("MAX(updated_at)"), Alias::new("changed"))
		.from(Alias::new("task_runs"))
		.and_where(Expr::col(Alias::new("workspace_id")).eq(Expr::value(ws)))
		.and_where(Expr::col(Alias::new("task_id")).eq(Expr::value(task)))
		.build(PostgresQueryBuilder);
	let row = TransactionExecutor::fetch_one(tx, &sql, convert_values(args)).await?;
	Row::from_backend(row).try_get("changed")
}

/// The value of `context_state` to load. What a Run said to its model comes only with one that can
/// still take a step: a Workspace keeps every Run that has ended, and their conversations are most
/// of its bytes. Everything else in the column is there, also what the server keeps beside it.
fn context_state(conversations: Conversations) -> String {
	let without = format!("context_state #- '{{harness,{CONVERSATION}}}'");
	match conversations {
		Conversations::LeftOut => without,
		Conversations::Loaded => {
			let ended: Vec<_> = RunPhase::ALL
				.iter()
				.filter(|phase| phase.has_ended())
				.map(|phase| format!("'{phase}'"))
				.collect();
			let ended = ended.join(", ");
			format!("CASE WHEN phase IN ({ended}) THEN {without} ELSE context_state END")
		}
	}
}

fn select_runs(ws: Uuid, only: Option<TaskId>, conversations: Conversations) -> (String, Values) {
	let columns = TaskRuns::field_metadata()
		.into_iter()
		.map(|field| field.db_column_name().to_owned())
		.filter(|column| column != "context_state")
		.map(Alias::new);
	// orm-query-exception: a JSON column without one path, which can be megabytes.
	let mut rows = Query::select();
	rows.columns(columns)
		.expr_as(
			Expr::cust(context_state(conversations)),
			Alias::new("context_state"),
		)
		.from(Alias::new("task_runs"))
		.and_where(Expr::col(Alias::new("workspace_id")).eq(Expr::value(ws)));
	if let Some(task) = only {
		rows.and_where(Expr::col(Alias::new("task_id")).eq(Expr::value(task.get())));
	}
	rows.build(PostgresQueryBuilder)
}

async fn rows(
	tx: &mut Tx,
	ws: Uuid,
	only: Option<TaskId>,
	conversations: Conversations,
) -> Result<Vec<TaskRuns>> {
	let (sql, args) = select_runs(ws, only, conversations);
	TransactionExecutor::fetch_all(tx, &sql, convert_values(args))
		.await?
		.into_iter()
		.map(|row| Row::from_backend(row).into_model())
		.collect()
}

impl Context {
	fn from_task(s: &TaskState, id: RunId, past_claims: Vec<WorkClaim>) -> Self {
		Self {
			participation: (s.runs.keys().next() == Some(&id)).then(|| Participation {
				agents: s.agents.clone(),
				available: s.available.clone(),
				duty_input: s.duty_input.clone(),
				dreaming_pending: s.dreaming_pending,
				discovery: s.discovery.clone(),
			}),
			harness: s.contexts.get(&id).cloned(),
			board_cursor: 0,
			inbox: s.inboxes.get(&id).map(Position::from),
			peer_wait: s.runs[&id].peer_wait.clone(),
			peer_wait_history: s.runs[&id].peer_wait_history.clone(),
			board_seen: s.inboxes.get(&id).and_then(|i| i.board_seen),
			retry_wait: s.retry_waits.get(&id).copied(),
			operation_wait: s.operation_waits.get(&id).copied(),
			wait_input: s.wait_inputs.get(&id).cloned(),
			past_claims,
		}
	}

	fn restore(self, s: &mut TaskState, id: RunId) {
		if let Some(p) = self.participation {
			s.agents = p.agents;
			s.available = p.available;
			s.duty_input = p.duty_input;
			s.dreaming_pending = p.dreaming_pending;
			s.discovery = p.discovery;
		}
		if let Some(context) = self.harness {
			s.contexts.insert(id, context);
		}
		if let Some(at) = self.retry_wait {
			s.retry_waits.insert(id, at);
		}
		if let Some(operation) = self.operation_wait {
			s.operation_waits.insert(id, operation);
		}
		if let Some(input) = self.wait_input {
			s.wait_inputs.insert(id, input);
		}
		let mut inbox = RunInbox::new(s.task.workspace_id, s.task.id, id);
		inbox.board_seen = self.board_seen;
		if let Some(i) = self.inbox {
			inbox.joined_at_task_seq = i.joined_at_task_seq;
			inbox.contiguous_task_seq = i.contiguous_task_seq;
			inbox.open_question_summarized_seq = i.open_question_summarized_seq;
			inbox.exceptions = i.exceptions;
			inbox.last_urgent_sent_at = i.last_urgent_sent_at;
			inbox.turn_budget = i.turn_budget;
			inbox.last_peer_interruption_at = i.last_peer_interruption_at;
			inbox.inference_completed_since_interruption = i.inference_completed_since_interruption;
			inbox.interruptions = i.interruptions;
		} else {
			inbox.contiguous_task_seq = self.board_cursor;
			inbox.open_question_summarized_seq = self.board_cursor;
		}
		s.inboxes.insert(id, inbox);
	}
}

pub(crate) fn run_from_row(row: &TaskRuns) -> Result<TaskRun> {
	Ok(TaskRun {
		id: row.id.into(),
		task_id: row.task_id.into(),
		workspace_id: row.workspace_id.into(),
		role_kind: row.role_kind.parse()?,
		agent_id: row.agent_id.clone(),
		agent_version: row.agent_version.clone(),
		is_task_local_specialist: row.is_task_local_specialist,
		phase: row.phase.parse()?,
		wait_reason: row
			.wait_reason
			.as_deref()
			.filter(|reason| *reason != RELEASED)
			.map(str::parse)
			.transpose()?,
		execution_generation: row.execution_generation.try_into()?,
		lease_holder_worker_id: row.lease_holder_worker_id.clone(),
		lease_expires_at: row.lease_expires_at,
		last_progress_at: row.last_progress_at,
		stall_warned_at: row.stall_warned_at,
		stall_paused_at: row.stall_paused_at,
		paused_at: row.paused_at,
		peer_wait: None,
		peer_wait_history: Default::default(),
		scratch_checkpoint_id: row.scratch_checkpoint_id,
		scratch_gap_detected: row.scratch_gap_detected,
		image_digest: row.image_digest.clone(),
	})
}

pub(super) async fn load(
	tx: &mut Tx,
	state: &mut WorkspaceState,
	metadata: &mut Metadata,
	only: Option<TaskId>,
	conversations: Conversations,
) -> Result<()> {
	let ws = state.workspace.id.get();
	let mut owners = BTreeMap::new();
	for row in task_rows!(TaskSpecialists, field_task_id, tx, ws, only) {
		let mut definition = row.definition;
		let specialist = Specialist {
			workspace_id: row.workspace_id.into(),
			task_id: row.task_id.into(),
			agent: AgentRef {
				agent_id: row.agent_id,
				agent_version: row.agent_version,
			},
			name: from_value(definition["name"].take())?,
			instructions: from_value(definition["instructions"].take())?,
			engine: from_value(definition["engine"].take())?,
			uses: from_value(definition["uses"].take())?,
			created_by_run_id: row.created_by_run_id.into(),
			created_at: row.created_at,
		};
		state
			.task_mut(specialist.task_id)?
			.specialists
			.insert(specialist.agent.clone(), specialist);
	}
	for row in rows(tx, ws, only, conversations).await? {
		let mut run = run_from_row(&row)?;
		let id = run.id;
		let s = state.task_mut(run.task_id)?;
		owners.insert(row.id, run.task_id);
		metadata
			.run_times
			.insert(id, (row.created_at, row.phase_changed_at));
		if let Some(key) = row.wait_key {
			s.wait_keys.insert(id, key);
		}
		if run.phase == RunPhase::Ready && row.wait_reason.is_some() {
			s.released_waits.insert(id);
		}
		let mut context: Context = from_value(row.context_state)?;
		run.peer_wait = context.peer_wait.take();
		run.peer_wait_history = std::mem::take(&mut context.peer_wait_history);
		context.retry_wait = row.retry_wait_at.or(context.retry_wait);
		let past = std::mem::take(&mut context.past_claims);
		if !past.is_empty() {
			metadata.past_claims.insert(id, past);
		}
		context.restore(s, id);
		if run.phase.has_ended() {
			s.contexts.leave_out_conversation_of(id);
		}
		s.run_phase_changed_at.insert(id, row.phase_changed_at);
		s.runs.insert(id, run);
	}
	for row in if only.is_none() {
		EgressGrants::rows(tx, ws).await?
	} else if owners.is_empty() {
		Vec::new()
	} else {
		EgressGrants::objects()
			.filter(EgressGrants::field_workspace_id().eq(ws))
			.filter(EgressGrants::field_run_id().is_in(owners.keys().copied()))
			.all_with_executor(tx)
			.await?
	} {
		let task_id = *owners.get(&row.run_id).ok_or_else(inconsistent)?;
		state.task_mut(task_id)?.grants.push(EgressGrant {
			workspace_id: row.workspace_id.into(),
			run_id: row.run_id.into(),
			execution_generation: row.execution_generation.try_into()?,
			created_at: row.created_at,
			revoked_at: row.revoked_at,
		});
	}
	let mut requests = task_rows!(TaskHelpRequests, field_task_id, tx, ws, only);
	requests.sort_unstable_by_key(|row| (row.created_at, row.id));
	for row in requests {
		let id = TaskId::from(row.task_id);
		metadata.help_ids.entry(id).or_default().push(row.id);
		state.task_mut(id)?.help.push(HelpRequest {
			task_id: id,
			goal_revision: row.goal_revision.try_into()?,
			agent: AgentRef {
				agent_id: row.agent_id,
				agent_version: row.agent_version,
			},
			need: row.need,
			requested_by: row
				.requested_by_run_ids
				.into_iter()
				.map(Into::into)
				.collect(),
			status: row.status.parse()?,
			admitted_run_id: row.admitted_run_id.map(Into::into),
			created_at: row.created_at,
		});
	}
	Ok(())
}

/// What `wait_reason` holds for a Run whose wait is over and that no Worker has taken yet.
const RELEASED: &str = "released";

pub(super) fn wait_reason(s: &TaskState, run: &TaskRun) -> Option<String> {
	if run.phase == RunPhase::Ready && s.released_waits.contains(&run.id) {
		return Some(RELEASED.into());
	}
	run.wait_reason.map(|reason| reason.to_string())
}

fn grant_row(grant: &EgressGrant) -> EgressGrants {
	EgressGrants {
		run_id: grant.run_id.get(),
		workspace_id: grant.workspace_id.get(),
		execution_generation: grant.execution_generation.get(),
		created_at: grant.created_at,
		revoked_at: grant.revoked_at,
	}
}

fn peer_deadline(s: &TaskState, id: RunId) -> Option<Time> {
	s.runs
		.get(&id)?
		.peer_wait
		.as_ref()
		.map(|wait| s.peer_wait_deadline(wait))
}

/// Whether [`Context::from_task`] gives the same for both, past claims aside.
fn same_context(prev: &TaskState, s: &TaskState, id: RunId) -> bool {
	let position = |s: &TaskState| {
		let inbox = s.inboxes.get(&id)?;
		Some((inbox.board_seen, Position::from(inbox)))
	};
	let peer_waits = |s: &TaskState| {
		let run = s.runs.get(&id)?;
		Some((run.peer_wait.clone(), run.peer_wait_history.clone()))
	};
	prev.contexts.is_same(&s.contexts, id)
		&& position(prev) == position(s)
		&& peer_waits(prev) == peer_waits(s)
		&& prev.retry_waits.get(&id) == s.retry_waits.get(&id)
		&& prev.operation_waits.get(&id) == s.operation_waits.get(&id)
		&& prev.wait_inputs.get(&id) == s.wait_inputs.get(&id)
		&& ((prev.runs.keys().next() != Some(&id) && s.runs.keys().next() != Some(&id))
			|| (prev.runs.keys().next() == s.runs.keys().next()
				&& prev.dreaming_pending == s.dreaming_pending
				&& prev.discovery == s.discovery
				&& prev.agents == s.agents
				&& prev.available == s.available
				&& prev.duty_input == s.duty_input))
}

/// The same for what the other columns take from the Task beside the Run itself.
fn same_wait(prev: &TaskState, s: &TaskState, id: RunId) -> bool {
	prev.wait_keys.get(&id) == s.wait_keys.get(&id)
		&& peer_deadline(prev, id) == peer_deadline(s, id)
		&& prev.released_waits.contains(&id) == s.released_waits.contains(&id)
}

/// Every column but `context_state` and those that find the row. A new column has to be named here.
fn beside_context(row: &TaskRuns) -> [FieldAssignment; 23] {
	let TaskRuns {
		id: _,
		workspace_id: _,
		task_id,
		role_kind,
		agent_id,
		agent_version,
		is_task_local_specialist,
		phase,
		phase_changed_at,
		wait_reason,
		wait_key,
		execution_generation,
		lease_holder_worker_id,
		lease_expires_at,
		last_progress_at,
		stall_warned_at,
		peer_wait_deadline_at,
		retry_wait_at,
		stall_paused_at,
		paused_at,
		scratch_checkpoint_id,
		scratch_gap_detected,
		image_digest,
		context_state: _,
		created_at,
		updated_at,
	} = row;
	[
		TaskRuns::field_task_id().assign(*task_id),
		TaskRuns::field_role_kind().assign(role_kind.clone()),
		TaskRuns::field_agent_id().assign(agent_id.clone()),
		TaskRuns::field_agent_version().assign(agent_version.clone()),
		TaskRuns::field_is_task_local_specialist().assign(*is_task_local_specialist),
		TaskRuns::field_phase().assign(phase.clone()),
		TaskRuns::field_phase_changed_at().assign(*phase_changed_at),
		TaskRuns::field_wait_reason().assign(wait_reason.clone()),
		TaskRuns::field_wait_key().assign(wait_key.clone()),
		TaskRuns::field_execution_generation().assign(*execution_generation),
		TaskRuns::field_lease_holder_worker_id().assign(lease_holder_worker_id.clone()),
		TaskRuns::field_lease_expires_at().assign(*lease_expires_at),
		TaskRuns::field_last_progress_at().assign(*last_progress_at),
		TaskRuns::field_stall_warned_at().assign(*stall_warned_at),
		TaskRuns::field_peer_wait_deadline_at().assign(*peer_wait_deadline_at),
		TaskRuns::field_retry_wait_at().assign(*retry_wait_at),
		TaskRuns::field_stall_paused_at().assign(*stall_paused_at),
		TaskRuns::field_paused_at().assign(*paused_at),
		TaskRuns::field_scratch_checkpoint_id().assign(*scratch_checkpoint_id),
		TaskRuns::field_scratch_gap_detected().assign(*scratch_gap_detected),
		TaskRuns::field_image_digest().assign(image_digest.clone()),
		TaskRuns::field_created_at().assign(*created_at),
		TaskRuns::field_updated_at().assign(*updated_at),
	]
}

fn row_of(row: &TaskRuns) -> QuerySet<TaskRuns> {
	TaskRuns::objects()
		.filter(TaskRuns::field_workspace_id().eq(row.workspace_id))
		.filter(TaskRuns::field_id().eq(row.id))
}

/// Save a Run whose `context_state` did not change. That can be megabytes, and a heartbeat comes
/// every few seconds.
async fn put_beside_context(tx: &mut Tx, row: &TaskRuns) -> Result<()> {
	let changed = row_of(row)
		.update_fields_with_conn(tx, beside_context(row))
		.await?;
	if changed != 1 {
		return Err(inconsistent());
	}
	Ok(())
}

/// What a Run said to its model as its row has it, for one that was loaded without that.
async fn stored_conversation(tx: &mut Tx, row: &TaskRuns) -> Result<Option<Value>> {
	let stored = row_of(row).all_with_executor(tx).await?.pop();
	let mut context = stored.ok_or_else(inconsistent)?.context_state;
	let harness = context.get_mut("harness").and_then(Value::as_object_mut);
	Ok(harness.and_then(|harness| harness.remove(CONVERSATION)))
}

fn with_conversation(mut context: Context, conversation: Option<Value>) -> Result<Context> {
	let harness = context.harness.get_or_insert_with(|| json!({}));
	let harness = harness.as_object_mut().ok_or_else(inconsistent)?;
	if harness.contains_key(CONVERSATION) {
		return Err(Error::Internal(
			"A Run that has ended got another conversation".into(),
		));
	}
	if let Some(conversation) = conversation {
		harness.insert(CONVERSATION.into(), conversation);
	}
	Ok(context)
}

/// How [`save`] writes `context_state`.
#[derive(Debug, PartialEq, Eq)]
enum ContextWrite {
	/// It did not change.
	Keep,
	/// It changed, and the conversation, which only the database has, goes back into it.
	BesideConversation,
	Whole,
}

fn context_write(
	old: Option<&TaskState>,
	s: &TaskState,
	id: RunId,
	superseded: &[WorkClaim],
) -> ContextWrite {
	let Some(prev) = old.filter(|prev| prev.runs.contains_key(&id)) else {
		return ContextWrite::Whole;
	};
	if same_context(prev, s, id) && superseded.iter().all(|claim| claim.holder_run_id != id) {
		ContextWrite::Keep
	} else if s.contexts.is_conversation_left_out(id) {
		ContextWrite::BesideConversation
	} else {
		ContextWrite::Whole
	}
}

pub(super) async fn save(
	tx: &mut Tx,
	old: Option<&TaskState>,
	s: &TaskState,
	superseded: &[WorkClaim],
	metadata: &Metadata,
	now: Time,
) -> Result<()> {
	// Revoke before updating the Run. The database trigger revokes any
	// remaining grants and forbids changing an existing revocation time.
	let old_grants = old.map_or(&[][..], |prev| &prev.grants[..]);
	for (prior, grant) in old_grants.iter().zip(&s.grants) {
		if prior != grant {
			grant_row(grant).put(tx).await?;
		}
	}
	for (&id, run) in &s.runs {
		let prior = old.and_then(|p| p.runs.get(&id));
		let write = context_write(old, s, id, superseded);
		if write == ContextWrite::Keep
			&& prior == Some(run)
			&& old.is_some_and(|prev| same_wait(prev, s, id))
		{
			continue;
		}
		let context = || {
			let past = metadata.past_claims.get(&id).cloned();
			Context::from_task(s, id, past.unwrap_or_default())
		};
		let (created_at, phase_at) = metadata.run_times.get(&id).copied().unwrap_or((now, now));
		let mut row = TaskRuns {
			id: id.get(),
			workspace_id: run.workspace_id.get(),
			task_id: run.task_id.get(),
			role_kind: run.role_kind.to_string(),
			agent_id: run.agent_id.clone(),
			agent_version: run.agent_version.clone(),
			is_task_local_specialist: run.is_task_local_specialist,
			phase: run.phase.to_string(),
			phase_changed_at: if prior.is_some_and(|r| r.phase == run.phase) {
				phase_at
			} else {
				now
			},
			wait_reason: wait_reason(s, run),
			wait_key: s.wait_keys.get(&id).cloned(),
			execution_generation: run.execution_generation.get(),
			lease_holder_worker_id: run.lease_holder_worker_id.clone(),
			lease_expires_at: run.lease_expires_at,
			last_progress_at: run.last_progress_at,
			stall_warned_at: run.stall_warned_at,
			peer_wait_deadline_at: peer_deadline(s, id),
			retry_wait_at: s.retry_waits.get(&id).copied(),
			stall_paused_at: run.stall_paused_at,
			paused_at: run.paused_at,
			scratch_checkpoint_id: run.scratch_checkpoint_id,
			scratch_gap_detected: run.scratch_gap_detected,
			image_digest: run.image_digest.clone(),
			// Otherwise this value is not written, or filled in below.
			context_state: if write == ContextWrite::Whole {
				to_value(context())?
			} else {
				Value::Null
			},
			created_at,
			updated_at: now,
		};
		if prior.is_none() {
			row.add(tx).await?;
		} else {
			match write {
				ContextWrite::Keep => put_beside_context(tx, &row).await?,
				ContextWrite::BesideConversation => {
					let conversation = stored_conversation(tx, &row).await?;
					row.context_state = to_value(with_conversation(context(), conversation)?)?;
					row.put(tx).await?;
				}
				ContextWrite::Whole => row.put(tx).await?,
			}
		}
		steps::note_condition(tx, old, s, run, now).await?;
	}
	// Apply atomic post-lease Execution Pod updates (H6) and mark Pods releasing when a Run
	// enters a terminal phase (ADR 0295, PL20), while preserving an active Pod across bounded
	// explicit-stop settling so the Worker can capture its final Release checkpoint (CK15).
	// Strictly ordered at rank 425 after TaskRuns (420) and before TaskSpecialists (430).
	for (&id, run) in &s.runs {
		let prior = old.and_then(|p| p.runs.get(&id));
		let settling_stop = run.phase == aidash_domain::RunPhase::Stopped
			&& s.scratch_settling(id)
				.ok()
				.flatten()
				.is_some_and(|settling| settling.active(run.execution_generation, now));
		let prior_settling_stop = prior.is_some_and(|p| {
			p.phase == aidash_domain::RunPhase::Stopped
				&& old
					.and_then(|prev| prev.scratch_settling(id).ok().flatten())
					.is_some_and(|settling| settling.active(p.execution_generation, now))
		});
		let should_release = !settling_stop
			&& run.phase.has_ended()
			&& (prior.is_some_and(|p| !p.phase.has_ended()) || prior_settling_stop);
		if should_release {
			let now_ts = crate::database::postgres_timestamp(now);
			ExecutionPods::objects()
				.filter(ExecutionPods::field_workspace_id().eq(run.workspace_id.get()))
				.filter(ExecutionPods::field_run_id().eq(id.get()))
				.filter(
					ExecutionPods::field_state()
						.ne(aidash_domain::RunPodState::Gone.as_str().to_owned()),
				)
				.update_fields_with_conn(
					tx,
					[
						ExecutionPods::field_state()
							.assign(aidash_domain::RunPodState::Releasing.as_str().to_owned()),
						ExecutionPods::field_idle_since().assign(None),
						ExecutionPods::field_release_at().assign(Some(now_ts)),
						ExecutionPods::field_reason()
							.assign(aidash_domain::PodReason::RunEnded.as_str().to_owned()),
						ExecutionPods::field_updated_at().assign(now_ts),
					],
				)
				.await?;
		} else if let Some(pod) = metadata.pod_updates.get(&id) {
			crate::store::execution_pods::row_from_pod(pod)?
				.put(tx)
				.await?;
		}
	}
	for (agent, specialist) in &s.specialists {
		// A definition that a Run made for this Task never changes.
		if old.is_some_and(|prev| prev.specialists.contains_key(agent)) {
			continue;
		}
		TaskSpecialists {
			id: Uuid::now_v7(),
			workspace_id: specialist.workspace_id.get(),
			task_id: specialist.task_id.get(),
			agent_id: agent.agent_id.clone(),
			agent_version: agent.agent_version.clone(),
			definition: json!({
				"name": specialist.name,
				"instructions": specialist.instructions,
				"engine": specialist.engine,
				"uses": specialist.uses,
			}),
			created_by_run_id: specialist.created_by_run_id.get(),
			created_at: specialist.created_at,
		}
		.add(tx)
		.await?;
	}
	steps::save(tx, old, s).await?;
	// A lease both acquired and returned inside one transaction was never
	// observable by the gateway. Only an active new grant may be admitted.
	for grant in s
		.grants
		.iter()
		.skip(old_grants.len())
		.filter(|g| g.revoked_at.is_none())
	{
		grant_row(grant).add(tx).await?;
	}
	for (index, help) in s.help.iter().enumerate() {
		let prior = old.and_then(|p| p.help.get(index));
		if prior == Some(help) {
			continue;
		}
		let id = if prior.is_some() {
			*metadata
				.help_ids
				.get(&s.task.id)
				.and_then(|v| v.get(index))
				.ok_or_else(inconsistent)?
		} else {
			Uuid::new_v4()
		};
		let normalized = help
			.need
			.split_whitespace()
			.map(str::to_lowercase)
			.collect::<Vec<_>>()
			.join(" ");
		let row = TaskHelpRequests {
			id,
			workspace_id: s.task.workspace_id.get(),
			task_id: help.task_id.get(),
			goal_revision: help.goal_revision.get(),
			agent_id: help.agent.agent_id.clone(),
			agent_version: help.agent.agent_version.clone(),
			need: help.need.clone(),
			need_sha256: format!("{:x}", Sha256::digest(normalized.as_bytes())),
			requested_by_run_ids: help.requested_by.iter().map(|id| id.get()).collect(),
			status: help.status.to_string(),
			admitted_run_id: help
				.admitted_run_id
				.filter(|_| help.status == HelpStatus::Admitted)
				.map(Into::into),
			created_at: help.created_at,
			updated_at: now,
		};
		if prior.is_none() {
			row.add(tx).await?;
		} else {
			row.put(tx).await?;
		}
	}
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;
	use aidash_application::test_support::participants;
	use aidash_domain::RunAuthority;

	/// Whether a change to a Run writes its `context_state` again.
	fn writes_context(change: impl FnOnce(&mut WorkspaceState, RunAuthority, Time)) -> bool {
		let now = Utc::now();
		let (mut state, leased) = participants(2, now);
		let auth = leased[0];
		let context = json!({CONVERSATION: {"steps": 1}});
		let task = state.task_mut(auth.task_id).unwrap();
		task.contexts.insert(auth.run_id, context);
		let before = state.tasks[&auth.task_id].clone();
		change(&mut state, auth, now);
		!same_context(&before, &state.tasks[&auth.task_id], auth.run_id)
	}

	#[test]
	fn a_heartbeat_leaves_the_conversation_alone_and_a_new_step_does_not() {
		assert!(!writes_context(|state, auth, now| {
			let lease = chrono::Duration::minutes(5);
			state.heartbeat(auth, lease, now).unwrap();
			let run = &state.tasks[&auth.task_id].runs[&auth.run_id];
			assert_eq!(run.lease_expires_at, Some(now + lease));
		}));
		assert!(writes_context(|state, auth, _| {
			let task = state.task_mut(auth.task_id).unwrap();
			task.contexts.get_mut(&auth.run_id).unwrap()[CONVERSATION]["steps"] = json!(2);
		}));
		assert!(writes_context(|state, auth, now| {
			let delay = chrono::Duration::seconds(30);
			state.wait_model_retry(auth, delay, now).unwrap();
		}));
	}

	/// The row has no column for these two, so a write beside the context would lose them.
	#[test]
	fn a_peer_wait_and_its_history_are_written_with_the_context() {
		let changes: [fn(&mut TaskRun, Time); 2] = [
			|run, at| {
				run.peer_wait = Some(PeerWaitRegistration {
					any_of: vec![],
					registered_at: at,
					registered_at_task_seq: 1,
					deadline_at: at,
					impossible: vec![],
				});
			},
			|run, _| run.peer_wait_history.last_match_task_seq = 7,
		];
		for change in changes {
			assert!(writes_context(|state, auth, now| {
				let task = state.task_mut(auth.task_id).unwrap();
				change(task.runs.get_mut(&auth.run_id).unwrap(), now);
			}));
		}
	}

	#[test]
	fn only_a_run_that_can_take_a_step_is_loaded_with_its_conversation() {
		let ws = Uuid::new_v4();
		let (sql, _) = select_runs(ws, None, Conversations::Loaded);
		assert!(!sql.contains("\"task_id\" ="), "{sql}");
		let without = "context_state #- '{harness,harness}'";
		let (_, cases) = sql.split_once("CASE WHEN phase IN (").expect(&sql);
		let (ended, rest) = cases.split_once(") THEN ").expect(&sql);
		assert_eq!(ended, "'retired', 'completed', 'stopped', 'failed'");
		let expected = format!("{without} ELSE context_state END AS \"context_state\"");
		assert!(rest.starts_with(&expected), "{sql}");
		for field in TaskRuns::field_metadata() {
			let column = format!("\"{}\"", field.db_column_name());
			assert!(sql.contains(&column), "{column} in {sql}");
		}

		let one = Some(TaskId::from(Uuid::new_v4()));
		let (sql, _) = select_runs(ws, one, Conversations::LeftOut);
		assert!(sql.contains("\"task_id\" ="), "{sql}");
		assert!(sql.contains(without) && !sql.contains("CASE"), "{sql}");
	}

	/// The conversation of an ended Run is only in the database, so no change may write the whole
	/// context from here.
	#[test]
	fn a_change_to_an_ended_run_never_writes_the_context_without_its_conversation() {
		let now = Utc::now();
		let (mut state, leased) = participants(2, now);
		let (auth, active) = (leased[0], leased[1]);
		let task = state.task_mut(auth.task_id).unwrap();
		for run in [auth.run_id, active.run_id] {
			task.contexts.insert(run, json!({CONVERSATION: ["said"]}));
		}
		// A Run that ends now was loaded with its conversation.
		let before = task.clone();
		task.runs.get_mut(&auth.run_id).unwrap().stop();
		task.retry_waits.insert(auth.run_id, now);
		let write = |before: &TaskState, task: &TaskState, run, claims: &[WorkClaim]| {
			context_write(Some(before), task, run, claims)
		};
		assert_eq!(write(&before, task, auth.run_id, &[]), ContextWrite::Whole);

		task.contexts.leave_out_conversation_of(auth.run_id);
		let before = task.clone();
		assert_eq!(write(&before, task, auth.run_id, &[]), ContextWrite::Keep);
		task.runs.get_mut(&auth.run_id).unwrap().last_progress_at = now;
		assert_eq!(write(&before, task, auth.run_id, &[]), ContextWrite::Keep);

		let claim = |run: RunId| WorkClaim {
			id: Uuid::new_v4().into(),
			workspace_id: auth.workspace_id,
			resource: aidash_domain::work_claims::ClaimedResource {
				task_id: auth.task_id,
				resource_kind: "page".into(),
				resource_key: "one".into(),
				input_version: "1".into(),
			},
			holder_run_id: run,
			claim_generation: serde_json::from_value(json!(1)).unwrap(),
			initial_granted_at: now,
			hard_cap_at: now,
			expires_at: now,
			released_at: None,
			waiting_run_ids: Vec::new(),
		};
		let beside = ContextWrite::BesideConversation;
		assert_eq!(
			write(&before, task, auth.run_id, &[claim(auth.run_id)]),
			beside
		);
		assert_eq!(
			write(&before, task, active.run_id, &[claim(active.run_id)]),
			ContextWrite::Whole
		);
		task.contexts.get_mut(&auth.run_id).unwrap()["live_preview"] = json!({"id": 1});
		assert_eq!(write(&before, task, auth.run_id, &[]), beside);

		let context = || Context::from_task(task, auth.run_id, vec![claim(auth.run_id)]);
		let written = with_conversation(context(), Some(json!(["said"]))).unwrap();
		let written = to_value(written).unwrap();
		assert_eq!(
			written["harness"],
			json!({"live_preview": {"id": 1}, CONVERSATION: ["said"]})
		);
		assert_eq!(written["past_claims"].as_array().unwrap().len(), 1);

		let silent = to_value(with_conversation(context(), None).unwrap()).unwrap();
		assert_eq!(silent["harness"], json!({"live_preview": {"id": 1}}));
		let bare = with_conversation(Context::default(), Some(json!(["said"]))).unwrap();
		assert_eq!(bare.harness, Some(json!({CONVERSATION: ["said"]})));
		let another = Context {
			harness: Some(json!({CONVERSATION: ["new"]})),
			..Default::default()
		};
		assert!(with_conversation(another, Some(json!(["said"]))).is_err());
	}

	fn row(now: Time) -> TaskRuns {
		TaskRuns {
			id: Uuid::new_v4(),
			workspace_id: Uuid::new_v4(),
			task_id: Uuid::new_v4(),
			role_kind: "participant".into(),
			agent_id: "reader".into(),
			agent_version: "1".into(),
			is_task_local_specialist: false,
			phase: "running".into(),
			phase_changed_at: now,
			wait_reason: None,
			wait_key: None,
			execution_generation: 2,
			lease_holder_worker_id: Some("worker".into()),
			lease_expires_at: Some(now),
			last_progress_at: now,
			stall_warned_at: None,
			peer_wait_deadline_at: None,
			retry_wait_at: None,
			stall_paused_at: None,
			paused_at: None,
			scratch_checkpoint_id: None,
			scratch_gap_detected: false,
			image_digest: None,
			context_state: Value::Null,
			created_at: now,
			updated_at: now,
		}
	}

	#[test]
	fn the_narrow_update_names_every_column_but_the_context_and_the_keys() {
		let row = row(Utc::now());
		let (sql, _) = row_of(&row)
			.update_fields_sql(beside_context(&row))
			.unwrap();
		let (set, found_by) = sql.split_once(" WHERE ").expect("an update of one row");
		for field in TaskRuns::field_metadata() {
			let column = format!("\"{}\"", field.db_column_name());
			let is_key = ["\"id\"", "\"workspace_id\""].contains(&column.as_str());
			let is_left = is_key || column == "\"context_state\"";
			assert_eq!(set.contains(&column), !is_left, "{column} in {sql}");
			assert_eq!(found_by.contains(&column), is_key, "{column} in {sql}");
		}
	}
}

/// Apart from the tests above, because these need PostgreSQL.
#[cfg(test)]
mod stored_tests {
	use super::*;
	use crate::{
		database::test_root,
		testing::{hire, workspace},
	};
	use aidash_application::ports::WorkspaceRepository;
	use aidash_domain::task::{GoalText, Leave, NewTask, TaskLimits};

	#[tokio::test]
	async fn an_ended_run_keeps_its_conversation_through_every_later_change() {
		let (_database, store, ws, person) = workspace().await;
		test_root(async |outside| {
			let agent = hire(&store, outside, ws, "reader", "Read the book.").await;
			let said = json!({"steps": 7, "history": ["Page 3 is missing."]});
			let kept = said.clone();
			let auth = store
				.transact(outside, ws, move |state, now| {
					let new = NewTask {
						id: Uuid::new_v4().into(),
						workspace_id: ws,
						requester: person,
						title: "Read the book".into(),
						goal: GoalText::parse("Read the book.")?,
						limits: TaskLimits {
							initial_participants: 2,
							..Default::default()
						},
						duty_event_id: None,
					};
					let id = state.start_task(new, &[agent], now)?;
					let run = *state.task(id)?.runs.keys().next().unwrap();
					let lease = chrono::Duration::minutes(5);
					let auth = state.acquire(id, run, "worker", lease, now)?;
					state.task_mut(id)?.keep(run, CONVERSATION, &kept)?;
					state.leave(auth, Leave::Retire, now)?;
					Ok(auth)
				})
				.await
				.unwrap();
			store
				.transact(outside, ws, move |state, _| {
					let task = state.task_mut(auth.task_id)?;
					assert!(task.contexts.is_conversation_left_out(auth.run_id));
					assert!(task.contexts[&auth.run_id].get(CONVERSATION).is_none());
					task.keep(auth.run_id, "live_preview", &json!({"id": 1}))
				})
				.await
				.unwrap();
			store
				.transact(outside, ws, move |state, now| {
					let task = state.task_mut(auth.task_id)?;
					assert_eq!(task.contexts[&auth.run_id]["live_preview"]["id"], 1);
					task.runs.get_mut(&auth.run_id).unwrap().last_progress_at = now;
					Ok(())
				})
				.await
				.unwrap();
			let rows = store
				.workspace_tx(outside, ws, async |tx| TaskRuns::rows(tx, ws.get()).await)
				.await
				.unwrap();
			let row = rows.iter().find(|row| row.id == auth.run_id.get()).unwrap();
			assert_eq!(row.context_state["harness"][CONVERSATION], said);
			assert_eq!(row.context_state["harness"]["live_preview"]["id"], 1);
		})
		.await;
	}
}
