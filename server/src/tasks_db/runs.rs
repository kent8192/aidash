use super::*;
use crate::database::native::Row;
use aidash_application::coordination::CONVERSATION;
use aidash_domain::{
	RunInbox, RunPhase, TaskRun, WorkClaim,
	egress::EgressGrant,
	ids::{MessageId, OperationId},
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
	query::{Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder},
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
	retry_wait: Option<Time>,
	operation_wait: Option<OperationId>,
	#[serde(deserialize_with = "present", skip_serializing_if = "Option::is_none")]
	wait_input: Option<Value>,
	/// Exclusive work that this Run held before somebody else got it.
	#[serde(skip_serializing_if = "Vec::is_empty")]
	past_claims: Vec<WorkClaim>,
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

/// [`TaskRuns::rows`] without what the Runs said to their models. Everything else in
/// `context_state` is there, also what the server keeps for them beside it.
async fn rows_without_conversations(tx: &mut Tx, ws: Uuid) -> Result<Vec<TaskRuns>> {
	let columns = TaskRuns::field_metadata()
		.into_iter()
		.map(|field| field.db_column_name().to_owned())
		.filter(|column| column != "context_state")
		.map(Alias::new);
	// orm-query-exception: a JSON column without one path, which can be megabytes.
	let (sql, args) = Query::select()
		.columns(columns)
		.expr_as(
			Expr::cust(format!("context_state #- '{{harness,{CONVERSATION}}}'")),
			Alias::new("context_state"),
		)
		.from(Alias::new("task_runs"))
		.and_where(Expr::col(Alias::new("workspace_id")).eq(Expr::value(ws)))
		.build(PostgresQueryBuilder);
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
			}),
			harness: s.contexts.get(&id).cloned(),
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
		s.inboxes.insert(id, inbox);
	}
}

pub(super) async fn load(
	tx: &mut Tx,
	state: &mut WorkspaceState,
	metadata: &mut Metadata,
	conversations: Conversations,
) -> Result<()> {
	let ws = state.workspace.id.get();
	let mut owners = BTreeMap::new();
	for row in TaskSpecialists::rows(tx, ws).await? {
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
	let rows = match conversations {
		Conversations::Loaded => TaskRuns::rows(tx, ws).await?,
		Conversations::LeftOut => rows_without_conversations(tx, ws).await?,
	};
	for row in rows {
		let run = TaskRun {
			id: row.id.into(),
			task_id: row.task_id.into(),
			workspace_id: row.workspace_id.into(),
			role_kind: row.role_kind.parse()?,
			agent_id: row.agent_id,
			agent_version: row.agent_version,
			is_task_local_specialist: row.is_task_local_specialist,
			phase: row.phase.parse()?,
			// A resumed Run keeps the word in its row until it goes on. It no longer waits.
			wait_reason: row
				.wait_reason
				.as_deref()
				.filter(|reason| *reason != RELEASED)
				.map(str::parse)
				.transpose()?,
			execution_generation: row.execution_generation.try_into()?,
			lease_holder_worker_id: row.lease_holder_worker_id,
			lease_expires_at: row.lease_expires_at,
			last_progress_at: row.last_progress_at,
			stall_warned_at: row.stall_warned_at,
			scratch_checkpoint_id: row.scratch_checkpoint_id,
			scratch_gap_detected: row.scratch_gap_detected,
		};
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
		let past = std::mem::take(&mut context.past_claims);
		if !past.is_empty() {
			metadata.past_claims.insert(id, past);
		}
		context.restore(s, id);
		s.run_phase_changed_at.insert(id, row.phase_changed_at);
		s.runs.insert(id, run);
	}
	for row in EgressGrants::rows(tx, ws).await? {
		let task_id = *owners.get(&row.run_id).ok_or_else(inconsistent)?;
		state.task_mut(task_id)?.grants.push(EgressGrant {
			workspace_id: row.workspace_id.into(),
			run_id: row.run_id.into(),
			execution_generation: row.execution_generation.try_into()?,
			created_at: row.created_at,
			revoked_at: row.revoked_at,
		});
	}
	let mut requests = TaskHelpRequests::rows(tx, ws).await?;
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

/// Whether [`Context::from_task`] gives the same for both, past claims aside.
fn same_context(prev: &TaskState, s: &TaskState, id: RunId) -> bool {
	prev.contexts.is_same(&s.contexts, id)
		&& prev.inboxes.get(&id).and_then(|i| i.board_seen)
			== s.inboxes.get(&id).and_then(|i| i.board_seen)
		&& prev.retry_waits.get(&id) == s.retry_waits.get(&id)
		&& prev.operation_waits.get(&id) == s.operation_waits.get(&id)
		&& prev.wait_inputs.get(&id) == s.wait_inputs.get(&id)
		&& ((prev.runs.keys().next() != Some(&id) && s.runs.keys().next() != Some(&id))
			|| (prev.runs.keys().next() == s.runs.keys().next()
				&& prev.dreaming_pending == s.dreaming_pending
				&& prev.agents == s.agents
				&& prev.available == s.available
				&& prev.duty_input == s.duty_input))
}

/// The same for what the other columns take from the Task beside the Run itself.
fn same_wait(prev: &TaskState, s: &TaskState, id: RunId) -> bool {
	prev.wait_keys.get(&id) == s.wait_keys.get(&id)
		&& prev.released_waits.contains(&id) == s.released_waits.contains(&id)
}

/// Every column but `context_state` and those that find the row. A new column has to be named here.
fn beside_context(row: &TaskRuns) -> [FieldAssignment; 18] {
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
		scratch_checkpoint_id,
		scratch_gap_detected,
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
		TaskRuns::field_scratch_checkpoint_id().assign(*scratch_checkpoint_id),
		TaskRuns::field_scratch_gap_detected().assign(*scratch_gap_detected),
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
		let keeps_context = prior.is_some()
			&& old.is_some_and(|prev| same_context(prev, s, id))
			&& superseded.iter().all(|claim| claim.holder_run_id != id);
		if keeps_context && prior == Some(run) && old.is_some_and(|prev| same_wait(prev, s, id)) {
			continue;
		}
		let (created_at, phase_at) = metadata.run_times.get(&id).copied().unwrap_or((now, now));
		let row = TaskRuns {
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
			scratch_checkpoint_id: run.scratch_checkpoint_id,
			scratch_gap_detected: run.scratch_gap_detected,
			// Left as it is in the database then, and not written from here.
			context_state: if keeps_context {
				Value::Null
			} else {
				to_value(Context::from_task(
					s,
					id,
					metadata.past_claims.get(&id).cloned().unwrap_or_default(),
				))?
			},
			created_at,
			updated_at: now,
		};
		if prior.is_none() {
			row.add(tx).await?;
		} else if keeps_context {
			put_beside_context(tx, &row).await?;
		} else {
			row.put(tx).await?;
		}
		steps::note_condition(tx, old, s, run, now).await?;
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

	#[test]
	fn the_narrow_update_names_every_column_but_the_context_and_the_keys() {
		let now = Utc::now();
		let row = TaskRuns {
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
			scratch_checkpoint_id: None,
			scratch_gap_detected: false,
			context_state: Value::Null,
			created_at: now,
			updated_at: now,
		};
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
