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
		orm::{Model, execution::convert_values},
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

fn same_context(prev: &TaskState, s: &TaskState, id: RunId) -> bool {
	prev.contexts.is_same(&s.contexts, id)
		&& prev.inboxes.get(&id).and_then(|i| i.board_seen)
			== s.inboxes.get(&id).and_then(|i| i.board_seen)
		&& prev.retry_waits.get(&id) == s.retry_waits.get(&id)
		&& prev.operation_waits.get(&id) == s.operation_waits.get(&id)
		&& prev.wait_inputs.get(&id) == s.wait_inputs.get(&id)
		&& prev.wait_keys.get(&id) == s.wait_keys.get(&id)
		&& prev.released_waits.contains(&id) == s.released_waits.contains(&id)
		&& ((prev.runs.keys().next() != Some(&id) && s.runs.keys().next() != Some(&id))
			|| (prev.runs.keys().next() == s.runs.keys().next()
				&& prev.dreaming_pending == s.dreaming_pending
				&& prev.agents == s.agents
				&& prev.available == s.available
				&& prev.duty_input == s.duty_input))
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
		if let Some(prev) = old
			&& prior == Some(run)
			&& same_context(prev, s, id)
			&& superseded.iter().all(|claim| claim.holder_run_id != id)
		{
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
			context_state: to_value(Context::from_task(
				s,
				id,
				metadata.past_claims.get(&id).cloned().unwrap_or_default(),
			))?,
			created_at,
			updated_at: now,
		};
		if prior.is_none() {
			row.add(tx).await?;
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
