//! An External Agent's part in a Run, one ACP turn after the other (ADR 0291).
//!
//! A turn is one job of the Runner under one operation. Its Worker opens it with a prompt and waits
//! for the job. Meanwhile the job reports to the API process: every tool call of the shared Task
//! ([`call_tool`]), what it saw ([`observe`]), each request of its model ([`admit_request`]) and at
//! last how the turn ended ([`complete`]). Both processes know a turn only by the state kept here,
//! so either one can close it, and a report that comes twice changes nothing.
//!
//! What a turn was told is kept until the Agent's session is known to have it. A turn that got lost
//! is told again.
mod ending;
mod events;
mod gateway;
mod prompt;
mod tools;
mod urgent;

pub(crate) use urgent::urgent_cancellation;
pub use urgent::{UrgentCancel, poll_urgent_cancellation};

pub use ending::{Completion, Outcome, Report, complete, complete_with_quota};
pub(crate) use ending::{returned, settle};
pub use events::{Record, observe};
pub use gateway::{Grant, admit_request, settle_request};
pub use tools::{Answer, Call, call_tool};

use crate::{activity, brief, coordination::Parting, dispatch};
use aidash_application::{
	Error, OutsideTx, Result,
	coordination::{InferenceRoute, WorkspaceState},
	ports::WorkspaceRepository,
	registry::{INFERENCE, Payer},
};
use aidash_domain::{
	AgentEngine, ExecutionGeneration, ForbiddenReason, RunAuthority, RunKind, TaskRun, TaskStatus,
	budgets::{NewReservation, Payment, Reserved},
	digest::raw_hex_sha256,
	external_agent::{ExternalAgentAuthMode, ExternalAgentSnapshot, GatewayCall, TurnChecks},
	ids::{AttemptId, GoalRevision, NoticeId, OperationId},
	projection::native::{Envelope, NativeMessage, Source},
	registry::EntityRef,
	run_activity::{ActivityUsage, NewActivity, RunActivityKind},
	task::{Leave, specialist::WorkingSet},
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::BTreeSet;
use uuid::Uuid;

/// Where a Run's context keeps the exchange with its External Agent.
const CONTEXT: &str = "acp";
const CHECKPOINTS: &str = "acp_work_checkpoints";

#[derive(Clone, Serialize, Deserialize)]
pub struct WorkCopy {
	pub operation: OperationId,
	pub size: u64,
	pub saved_at: DateTime<Utc>,
	digest: String,
}

#[derive(Default, Serialize, Deserialize)]
pub struct WorkCheckpoints {
	pub latest: Option<WorkCopy>,
	pub fallback: Option<WorkCopy>,
	pub failed_at: Option<DateTime<Utc>>,
	pub recovery_gap: bool,
}

impl WorkCheckpoints {
	pub fn load(
		task: &aidash_application::coordination::TaskState,
		run: aidash_domain::RunId,
	) -> Result<Self> {
		Ok(task.kept(run, CHECKPOINTS)?.unwrap_or_default())
	}

	/// Total compressed archive bytes currently retained by ACP `WorkCheckpoints`
	/// (`latest` plus `fallback` when both exist).
	pub fn retained_bytes(&self) -> u64 {
		self.latest
			.as_ref()
			.map_or(0, |c| c.size)
			.saturating_add(self.fallback.as_ref().map_or(0, |c| c.size))
	}

	fn commit(&mut self, copy: WorkCopy) {
		if let Some(old) = self.latest.replace(copy)
			&& self
				.latest
				.as_ref()
				.is_some_and(|new| new.digest != old.digest)
		{
			self.fallback = Some(old);
		}
		self.failed_at = None;
	}
}

/// Fence a recovery decision against both a new turn and a concurrent restore.
pub fn recover_work(
	state: &mut WorkspaceState,
	auth: RunAuthority,
	operation: OperationId,
	expected: OperationId,
	fallback: Option<OperationId>,
	now: DateTime<Utc>,
) -> Result<Turn> {
	recover_work_with_quota(
		state,
		auth,
		operation,
		expected,
		fallback,
		aidash_domain::CheckpointPolicy::default().quota_bytes,
		now,
	)
}

/// Same as [`recover_work`], persisting the Deployment's configured `quota_bytes`.
pub fn recover_work_with_quota(
	state: &mut WorkspaceState,
	auth: RunAuthority,
	operation: OperationId,
	expected: OperationId,
	fallback: Option<OperationId>,
	quota_bytes: u64,
	now: DateTime<Utc>,
) -> Result<Turn> {
	let current = turn(state, auth, operation, now)?;
	let mut copies = WorkCheckpoints::load(state.task(auth.task_id)?, auth.run_id)?;
	if current.work != Some(expected)
		|| copies.latest.as_ref().map(|c| c.operation) != Some(expected)
		|| fallback.is_some() && fallback != copies.fallback.as_ref().map(|c| c.operation)
	{
		return Err(Error::Conflict(
			"Work checkpoint changed during recovery".into(),
		));
	}
	let mut exchange = Exchange::load(state, auth)?;
	copies.latest = copies
		.fallback
		.take()
		.filter(|c| Some(c.operation) == fallback);
	copies.recovery_gap = true;
	exchange.work = fallback;
	let open = exchange
		.turn_mut(operation)
		.ok_or(Error::ForbiddenBecause(ForbiddenReason::WrongScope))?;
	let notice = match &copies.latest {
		Some(copy) => format!("The newest /work checkpoint failed verification. Restored the copy from {}. Recheck missing changes before continuing.", copy.saved_at),
		None => "No /work checkpoint passed verification. The working directory is empty. Recheck missing changes before continuing.".to_owned(),
	};
	open.prompt.push_str("\n\n");
	open.prompt.push_str(&notice);
	state
		.task_mut(auth.task_id)?
		.keep(auth.run_id, CHECKPOINTS, &copies)?;
	let restored = copies.latest.as_ref().map(|c| (c.saved_at, c.size));
	state.record_acp_work_recovered(auth, restored, copies.retained_bytes(), quota_bytes, now)?;
	exchange.save(state, auth)?;
	turn(state, auth, operation, now)
}

/// Record the blob in the open operation. Only closing that operation can promote it.
pub fn stage_work(
	state: &mut WorkspaceState,
	auth: RunAuthority,
	operation: OperationId,
	size: u64,
	digest: aidash_domain::capabilities::Digest,
	now: DateTime<Utc>,
) -> Result<()> {
	state.admit(auth, now)?;
	let mut exchange = Exchange::load(state, auth)?;
	let open = exchange
		.turn_mut(operation)
		.filter(|open| open.generation == auth.generation)
		.ok_or(Error::ForbiddenBecause(ForbiddenReason::WrongScope))?;
	open.pending_work = Some(WorkCopy {
		operation,
		size,
		digest: digest.to_string(),
		saved_at: now,
	});
	exchange.save(state, auth)
}

/// What one job needs to take a turn. The manifest is made from it.
#[derive(Debug, Clone, PartialEq)]
pub struct Turn {
	pub operation: OperationId,
	pub authority: RunAuthority,
	pub role: RunKind,
	/// Its guidance is the Agent's instructions, which the prompt of a new session has already.
	pub agent: ExternalAgentSnapshot,
	pub auth_mode: ExternalAgentAuthMode,
	pub uses: WorkingSet,
	/// The session to go on with, restored from the archive that this operation saved.
	pub session: Option<(String, OperationId)>,
	/// The operation whose archive of `/work` is the newest.
	pub work: Option<OperationId>,
	pub prompt: String,
	pub started_at: DateTime<Utc>,
}

/// What ends a turn at once, as a job is told.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Cut {
	Stop,
	/// The Goal is reached.
	Completed,
	AccessLost,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Exchange {
	context_window: Option<usize>,
	restore_input: Vec<NativeMessage>,
	session: Option<Session>,
	work: Option<OperationId>,
	/// What the next prompt tells.
	parts: Vec<NativeMessage>,
	/// The question whose answer the Run waits for.
	question: Option<Envelope>,
	open: Option<Open>,
	/// A turn that has ended and that nobody has acted on yet.
	ended: Option<Ended>,
	/// How many turns in a row broke off without a reason that passes.
	broken: u32,
}

#[derive(Serialize, Deserialize)]
struct Session {
	id: String,
	engine: AgentEngine,
	/// The Goal it was told.
	goal: GoalRevision,
	saved_by: OperationId,
}

/// The turn whose job runs.
#[derive(Serialize, Deserialize)]
struct Open {
	pending_work: Option<WorkCopy>,
	operation: OperationId,
	generation: ExecutionGeneration,
	started_at: DateTime<Utc>,
	role: RunKind,
	agent: ExternalAgentSnapshot,
	auth_mode: ExternalAgentAuthMode,
	uses: WorkingSet,
	goal: GoalRevision,
	prompt: String,
	/// Everything it was told, Notices beside tool results included.
	parts: Vec<NativeMessage>,
	/// The last record of the job that was taken in.
	seen: Option<u64>,
	/// The model that the harness says it uses.
	model: Option<String>,
	/// How many tokens of its context window the session fills, and of how many.
	context: Option<(u64, u64)>,
	/// The tools that the harness has run in this turn, the latest last.
	#[serde(default)]
	calls: Vec<events::OpenCall>,
	receipts: Vec<tools::Receipt>,
	#[serde(default)]
	active_gateway_attempts: BTreeSet<AttemptId>,
	#[serde(default)]
	urgent_cancel: Option<UrgentCancel>,
	#[serde(default)]
	deferred_urgent_count: u64,
	#[serde(default)]
	deferred_since: Option<DateTime<Utc>>,
	#[serde(default)]
	deferred_ids: BTreeSet<NoticeId>,
	#[serde(default)]
	deferral_latency_ms: Option<i64>,
	parting: Option<Parting>,
	/// Since when another execution of the Run waits for its report.
	orphaned_at: Option<DateTime<Utc>>,
}

#[derive(Serialize, Deserialize)]
struct Ended {
	#[serde(default)]
	reconsider: bool,
	generation: ExecutionGeneration,
	/// `None` for a turn that nobody reported on.
	outcome: Option<Outcome>,
	/// What the Agent said last.
	words: String,
	parting: Option<Parting>,
}

impl Exchange {
	fn load(state: &WorkspaceState, auth: RunAuthority) -> Result<Self> {
		let saved = state.task(auth.task_id)?.kept(auth.run_id, CONTEXT)?;
		Ok(saved.unwrap_or_default())
	}

	fn save(&self, state: &mut WorkspaceState, auth: RunAuthority) -> Result<()> {
		state
			.task_mut(auth.task_id)?
			.keep(auth.run_id, CONTEXT, self)
	}

	/// The open turn, if it is this operation's.
	fn turn_mut(&mut self, operation: OperationId) -> Option<&mut Open> {
		self.open
			.as_mut()
			.filter(|open| open.operation == operation)
	}

	fn turn_of(&self, auth: RunAuthority, open: &Open) -> Turn {
		Turn {
			operation: open.operation,
			authority: auth,
			role: open.role,
			agent: open.agent.clone(),
			auth_mode: open.auth_mode,
			uses: open.uses.clone(),
			session: self
				.session
				.as_ref()
				.map(|session| (session.id.clone(), session.saved_by)),
			work: self.work,
			prompt: open.prompt.clone(),
			started_at: open.started_at,
		}
	}
}

impl Open {
	fn model_name(&self) -> String {
		self.model
			.clone()
			.unwrap_or_else(|| route_model(&self.agent))
	}
}

/// What a turn of `agent` is listed under before the harness has named a model.
fn route_model(agent: &ExternalAgentSnapshot) -> String {
	agent
		.model
		.clone()
		.unwrap_or_else(|| agent.harness.to_string())
}

/// Read the turn again that a job of `operation` takes. Only the current execution gets it.
pub fn turn(
	state: &WorkspaceState,
	auth: RunAuthority,
	operation: OperationId,
	now: DateTime<Utc>,
) -> Result<Turn> {
	state.admit(auth, now)?;
	let exchange = Exchange::load(state, auth)?;
	let open = exchange
		.open
		.as_ref()
		.filter(|open| {
			open.operation == operation
				&& open.generation == auth.generation
				&& open.urgent_cancel.is_none()
		})
		.ok_or(Error::ForbiddenBecause(ForbiddenReason::WrongScope))?;
	let mut turn = exchange.turn_of(auth, open);
	add_recall(
		&mut turn,
		state,
		auth,
		exchange.session.as_ref().map(|s| s.goal),
		open.goal,
		now,
	)?;
	Ok(turn)
}

fn add_recall(
	turn: &mut Turn,
	state: &WorkspaceState,
	auth: RunAuthority,
	told: Option<GoalRevision>,
	goal: GoalRevision,
	now: DateTime<Utc>,
) -> Result<()> {
	if told != Some(goal)
		&& state.task(auth.task_id)?.task.current_goal_revision == goal
		&& let Some(recall) = state.recall(auth, 2500, now)?
	{
		turn.prompt.push_str("\n\n");
		turn.prompt.push_str(&prompt::data(&recall.to_string()));
	}
	Ok(())
}

/// Begin the next turn. `None` if the Run was let go of instead.
pub(crate) async fn open(
	outside: &mut OutsideTx,
	repo: &impl WorkspaceRepository,
	auth: RunAuthority,
) -> Result<Option<Turn>> {
	let opened = repo
		.transact_task(
			outside,
			auth.workspace_id,
			auth.task_id,
			move |state, now| begin(state, auth, now),
		)
		.await;
	let error = match opened {
		Err(error) => error,
		opened => return opened,
	};
	if !dispatch::is_out_of_calls(&error) {
		return Err(error);
	}
	repo.transact_task(
		outside,
		auth.workspace_id,
		auth.task_id,
		move |state, now| state.leave(auth, Leave::Failed, now),
	)
	.await?;
	Ok(None)
}

fn begin(
	state: &mut WorkspaceState,
	auth: RunAuthority,
	now: DateTime<Utc>,
) -> Result<Option<Turn>> {
	let run = state.admit(auth, now)?.clone();
	if state.wait_model_unbound(auth, now)? {
		return Ok(None);
	}
	let task = state.task(auth.task_id)?.task.clone();
	let purpose = run.role_kind.into();
	let definition = state.definition(&run)?.agent;
	let Some(agent) = snapshot(&run, &definition.engine, definition.instructions) else {
		// Its engine is a Model by now, which the next lease finds.
		state.leave(auth, Leave::Yield, now)?;
		return Ok(None);
	};
	let auth_mode = admit(state, &run, &agent, auth, now)?;

	let mut exchange = Exchange::load(state, auth)?;
	if exchange.open.is_some() || exchange.ended.is_some() {
		return Err(Error::Conflict("previous turn has not settled".into()));
	}
	if exchange
		.session
		.as_ref()
		.is_some_and(|session| session.engine != definition.engine)
	{
		exchange.session = None;
		exchange.context_window = None;
		exchange.parts.append(&mut exchange.restore_input);
	}
	let mut parts = std::mem::take(&mut exchange.parts);
	let input = state
		.task_mut(auth.task_id)?
		.wait_inputs
		.remove(&auth.run_id);
	if let Some(input) = input {
		parts.push(brief::resolved(exchange.question.take(), input));
	}
	state.begin_notice_turn(auth, exchange.context_window, now)?;
	if let Some(news) = state.turn(auth, now)? {
		activity::notices(state, auth, &news.notices, now)?;
		parts.insert(
			0,
			brief::data(Source::TurnNotice, serde_json::to_value(news)?),
		);
	}
	let goal = task.current_goal_revision;
	let told = exchange.session.as_ref().map(|session| session.goal);
	let prompt = prompt::Prompt {
		opens_session: exchange.session.is_none(),
		instructions: agent.guidance.as_deref().unwrap_or_default(),
		role: run.role_kind,
		task: (told != Some(goal))
			.then(|| brief::input(state, auth, run.role_kind))
			.transpose()?,
		parts: &parts,
	}
	.text(auth);

	let operation = OperationId::from(Uuid::now_v7());
	let route = InferenceRoute {
		model: route_model(&agent),
		connection_id: agent.connection_id,
	};
	let label = route.model.clone();
	// With a Connection, the gateway writes down each request of its model.
	let reservation = NewReservation {
		attempt_id: attempt(operation),
		tenant_id: state.tenant.id,
		authority: auth,
		purpose,
		request_digest: raw_hex_sha256(prompt.as_bytes()),
		payment: match route.payment() {
			Payment::Metered => Payment::PerRequest,
			other => other,
		},
	};
	if !matches!(
		state.reserve_inference(reservation, route, now)?,
		Reserved::Fresh(_)
	) {
		return Err(Error::Conflict("turn was already opened".into()));
	}
	state.record_activity(
		auth.task_id,
		auth.run_id,
		NewActivity {
			kind: RunActivityKind::AcpTurnStarted,
			label,
			status: None,
			started_at: now,
			finished_at: None,
			usage: ActivityUsage::default(),
			payload: Map::from_iter([("operation_id".to_owned(), json!(operation))]),
		},
	)?;
	let open = Open {
		pending_work: None,
		operation,
		generation: auth.generation,
		started_at: now,
		role: run.role_kind,
		agent,
		auth_mode,
		uses: definition.uses,
		goal,
		prompt,
		parts,
		seen: None,
		model: None,
		context: None,
		calls: Vec::new(),
		receipts: Vec::new(),
		active_gateway_attempts: BTreeSet::new(),
		urgent_cancel: None,
		deferred_since: None,
		deferred_ids: BTreeSet::new(),
		deferred_urgent_count: 0,
		deferral_latency_ms: None,
		parting: None,
		orphaned_at: None,
	};
	let mut turn = exchange.turn_of(auth, &open);
	add_recall(&mut turn, state, auth, told, goal, now)?;
	exchange.open = Some(open);
	exchange.save(state, auth)?;
	Ok(Some(turn))
}

/// The reservation of a turn has the id of its operation.
fn attempt(operation: OperationId) -> AttemptId {
	operation.get().into()
}

fn snapshot(
	run: &TaskRun,
	engine: &AgentEngine,
	instructions: String,
) -> Option<ExternalAgentSnapshot> {
	match engine {
		AgentEngine::InternalModel { .. } => None,
		AgentEngine::ExternalAcp {
			harness,
			model,
			connection_id,
		} => Some(ExternalAgentSnapshot {
			entry: EntityRef {
				id: run.agent_id.clone(),
				version: run.agent_version.clone(),
			},
			harness: *harness,
			model: model.clone(),
			connection_id: *connection_id,
			guidance: (!instructions.is_empty()).then_some(instructions),
		}),
	}
}

/// Whether `agent` may call its model now. Its Connection has to permit the use of a model at the
/// host that gets the key.
fn admit(
	state: &WorkspaceState,
	run: &TaskRun,
	agent: &ExternalAgentSnapshot,
	auth: RunAuthority,
	now: DateTime<Utc>,
) -> Result<ExternalAgentAuthMode> {
	let payer = state.payer(run)?;
	let gateway = match &payer {
		Payer::Connection {
			connection,
			destination,
		} => Some(GatewayCall {
			connection: state.connection(connection.id())?,
			destination,
			operation: INFERENCE,
		}),
		Payer::Subscription(_) | Payer::Nobody => None,
	};
	Ok(agent.admit_turn(
		TurnChecks {
			tenant: &state.tenant,
			workspace: &state.workspace,
			offering: state.offering,
			gateway,
			task: &state.task(auth.task_id)?.task,
			run,
			authority: &auth,
		},
		now,
	)?)
}

/// Why the execution of `auth` may not go on, if it may not.
fn cut(state: &WorkspaceState, auth: RunAuthority, now: DateTime<Utc>) -> Result<Option<Cut>> {
	if state.admit(auth, now).is_ok() {
		return Ok(None);
	}
	let task = state.task(auth.task_id)?;
	Ok(Some(if task.task.status == TaskStatus::Completed {
		Cut::Completed
	} else if state.access(task.task.requester_identity_id).is_err() {
		Cut::AccessLost
	} else {
		Cut::Stop
	}))
}

/// A note of the host for the next prompt.
fn note(content: Value) -> NativeMessage {
	brief::data(Source::PodNotice, content)
}

#[cfg(test)]
mod tests;
