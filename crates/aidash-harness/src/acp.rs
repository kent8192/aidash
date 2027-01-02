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

#[cfg(test)]
pub(crate) use ending::settle;
pub use ending::{Completion, Outcome, Report, TurnUsage, complete, complete_with_quota};
pub(crate) use ending::{SettleOutcome, commit_wait_with_checkpoint, returned, settle_if_no_wait};
pub use events::{Record, observe};
pub use gateway::{Grant, GrantPayer, admit_request, settle_request};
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
	agent_result::Explain,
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
	/// Server-held Claude Code OAuth credential generation initially resolved for this turn
	/// (ADR 0295 M6). Never overwritten by later generations within the same turn.
	pub subscription_credential_generation: Option<i64>,
	/// Exact server-held Claude Code OAuth credential generation that upstream rejected with 401
	/// during this turn (ADR 0295 M-R2-07), when observed by the Egress gateway.
	pub rejected_subscription_generation: Option<i64>,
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
	/// Monotonic count of turns that were sent (completed or lost) across the whole Run,
	/// used as `last_step` during Scratch recovery (ADR 0295 M7).
	completed_turns: u64,
	/// Highest turn count whose `/work` state is known to have completed cleanly without loss,
	/// used as `through_step` when saving checkpoints so a restored mirror after a lost Pod
	/// never hides the missing turn (ADR 0295 H-R2-03).
	#[serde(default)]
	synced_turns: u64,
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
	/// Whether any Egress gateway sub-attempt was opened during this turn (persists after
	/// `settle_request` removes finished attempts from `active_gateway_attempts`, ADR 0298).
	#[serde(default)]
	had_gateway_attempts: bool,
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
	/// Server-held OAuth credential generation initially resolved for this turn (ADR 0295 M6).
	#[serde(default)]
	subscription_credential_generation: Option<i64>,
	/// Exact server-held OAuth credential generation that received HTTP 401 from upstream
	/// during this turn (ADR 0295 M-R2-07).
	#[serde(default)]
	rejected_subscription_generation: Option<i64>,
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
			subscription_credential_generation: open.subscription_credential_generation,
			rejected_subscription_generation: open.rejected_subscription_generation,
		}
	}
}

/// Monotonic count of ACP turns that were sent (completed or lost) across the whole Run,
/// used as `last_step` during Scratch recovery (ADR 0295 M7).
pub fn completed_turns(state: &WorkspaceState, auth: RunAuthority) -> Result<u64> {
	Ok(Exchange::load(state, auth)?.completed_turns)
}

/// Highest ACP turn count whose `/work` state is verified intact (not lost mid-turn),
/// used as `through_step` for Step/Periodic/Release checkpoints (ADR 0295 H-R2-03).
pub fn checkpoint_turns(state: &WorkspaceState, auth: RunAuthority) -> Result<u64> {
	Ok(Exchange::load(state, auth)?.synced_turns)
}

/// Clamp `synced_turns` down to `max_step` when a mid-lease Execution Pod loss rolls back
/// the Worker mirror after `/complete` arrived (ADR 0295 H-R3-02, M-R4-04). Always verifies
/// current lease authority (`state.admit`) first so a stale Worker can never rewind a
/// successor Worker's `synced_turns`. No-op when `synced_turns` is already `<= max_step`
/// (including non-ACP Runs).
pub fn cap_synced_turns(
	state: &mut WorkspaceState,
	auth: RunAuthority,
	max_step: u64,
	now: DateTime<Utc>,
) -> Result<()> {
	state.admit(auth, now)?;
	let mut exchange = Exchange::load(state, auth)?;
	if exchange.synced_turns > max_step {
		exchange.synced_turns = max_step;
		exchange.save(state, auth)?;
	}
	Ok(())
}

/// Record the initial server-held OAuth credential generation resolved for `operation`
/// without letting a later mid-turn re-login overwrite the generation already handed to an
/// earlier in-flight request (ADR 0295 M6, M-R2-07).
pub async fn record_subscription_generation(
	outside: &mut OutsideTx,
	repo: &impl WorkspaceRepository,
	auth: RunAuthority,
	operation: OperationId,
	generation: i64,
) -> Result<()> {
	repo.transact_task(outside, auth.workspace_id, auth.task_id, move |state, _| {
		let mut exchange = Exchange::load(state, auth)?;
		if let Some(open) = exchange.turn_mut(operation) {
			open.subscription_credential_generation
				.get_or_insert(generation);
			exchange.save(state, auth)?;
		}
		Ok(())
	})
	.await
}

/// Record the exact server-held OAuth credential generation that received HTTP 401 from upstream
/// during `operation` so `complete()` never revokes a newer login while still catching a broken
/// newer login that itself receives 401 (ADR 0295 M-R2-07).
pub async fn record_rejected_subscription_generation(
	outside: &mut OutsideTx,
	repo: &impl WorkspaceRepository,
	auth: RunAuthority,
	operation: OperationId,
	generation: i64,
) -> Result<()> {
	repo.transact_task(outside, auth.workspace_id, auth.task_id, move |state, _| {
		let mut exchange = Exchange::load(state, auth)?;
		if let Some(open) = exchange.turn_mut(operation) {
			open.rejected_subscription_generation = Some(
				open.rejected_subscription_generation
					.map_or(generation, |prev| prev.max(generation)),
			);
			exchange.save(state, auth)?;
		}
		Ok(())
	})
	.await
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

/// Outcome of attempting to open the next ACP turn without releasing the lease prematurely.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum OpenOutcome {
	Turn(Box<Turn>),
	/// The Run already ended (e.g. out of calls -> `Leave::Failed`).
	Ended,
	/// Cannot start a turn right now (unbound model/account or engine switched to InternalModel).
	/// Caller MUST suspend the Execution Pod, save a release checkpoint, and then call
	/// [`commit_open_leave`] (ADR 0295 H5).
	NeedsLeave,
}

/// Begin the next turn, or return [`OpenOutcome::NeedsLeave`] before mutating the lease when
/// waiting or yielding so the Worker can suspend and checkpoint the Execution Pod first.
pub(crate) async fn open_if_ready(
	outside: &mut OutsideTx,
	repo: &impl WorkspaceRepository,
	auth: RunAuthority,
) -> Result<OpenOutcome> {
	open_with(outside, repo, auth, false).await
}

/// Begin the next turn. `None` if the Run was let go of instead (direct unit-test helper).
#[cfg(test)]
pub(crate) async fn open(
	outside: &mut OutsideTx,
	repo: &impl WorkspaceRepository,
	auth: RunAuthority,
) -> Result<Option<Turn>> {
	match open_with(outside, repo, auth, true).await? {
		OpenOutcome::Turn(turn) => Ok(Some(*turn)),
		OpenOutcome::Ended | OpenOutcome::NeedsLeave => Ok(None),
	}
}

async fn open_with(
	outside: &mut OutsideTx,
	repo: &impl WorkspaceRepository,
	auth: RunAuthority,
	allow_leave: bool,
) -> Result<OpenOutcome> {
	let opened = repo
		.transact_task(
			outside,
			auth.workspace_id,
			auth.task_id,
			move |state, now| begin(state, auth, now, allow_leave),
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
	Ok(OpenOutcome::Ended)
}

/// Commit a post-suspend release checkpoint together with the wait or yield that prevented
/// opening a turn (ADR 0295 H5). Re-evaluates the condition inside the transaction and returns
/// whether the Run reached a terminal phase.
pub(crate) async fn commit_open_leave(
	outside: &mut OutsideTx,
	repo: &impl WorkspaceRepository,
	auth: RunAuthority,
	copy: Option<aidash_domain::CheckpointRecord>,
	leave_how: aidash_domain::PodLeave,
	quota_bytes: u64,
) -> Result<bool> {
	repo.transact_task(
		outside,
		auth.workspace_id,
		auth.task_id,
		move |state, now| {
			if let Some(copy) = &copy {
				state.commit_checkpoint_with_quota(auth, copy.clone(), quota_bytes, now)?;
			}
			let run = state.admit(auth, now)?.clone();
			if !state.wait_model_unbound(auth, now)? {
				let definition = state.definition(&run)?.agent;
				if snapshot(&run, &definition.engine, definition.instructions).is_none() {
					state.leave(auth, Leave::Yield, now)?;
				} else if let Err(Error::ForbiddenBecause(
					ForbiddenReason::CredentialsNotIsolated,
				)) = state.payer(&run)
				{
					record_not_isolated(state, auth, now)?;
				} else {
					// The Execution Pod is already suspended for this generation (for example
					// the account came back while checkpointing); yield so the next generation
					// rebinds cleanly.
					state.leave(auth, Leave::Yield, now)?;
				}
			}
			let ended = state
				.task(auth.task_id)?
				.run(auth.run_id)?
				.phase
				.has_ended();
			if !ended {
				state.note_pod_leave(auth, leave_how)?;
			}
			Ok(ended)
		},
	)
	.await
}

fn begin(
	state: &mut WorkspaceState,
	auth: RunAuthority,
	now: DateTime<Utc>,
	allow_leave: bool,
) -> Result<OpenOutcome> {
	let run = state.admit(auth, now)?.clone();
	if !allow_leave {
		if state.is_model_unbound(auth, now)? {
			return Ok(OpenOutcome::NeedsLeave);
		}
	} else if state.wait_model_unbound(auth, now)? {
		return Ok(OpenOutcome::Ended);
	}
	let task = state.task(auth.task_id)?.task.clone();
	let purpose = run.role_kind.into();
	let definition = state.definition(&run)?.agent;
	let Some(agent) = snapshot(&run, &definition.engine, definition.instructions) else {
		if !allow_leave {
			return Ok(OpenOutcome::NeedsLeave);
		}
		// Its engine is a Model by now, which the next lease finds.
		state.leave(auth, Leave::Yield, now)?;
		return Ok(OpenOutcome::Ended);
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
	// Brokered and API-key turns route every model request through the Egress gateway, where each
	// request records its own reservation (`Metered` or `Included`), so the outer turn reserves
	// `PerRequest` and is never counted twice. Delegated-sandbox subscription turns (`Antigravity`,
	// ADR 0298) bypass the Egress gateway and settle usage directly on the turn reservation
	// (`Included`).
	let payment = if auth_mode == ExternalAgentAuthMode::SubscriptionOAuth
		&& agent.harness.oauth_isolation()
			== aidash_domain::external_agent::OauthIsolation::DelegatedSandbox
	{
		Payment::Included
	} else {
		Payment::PerRequest
	};
	let reservation = NewReservation {
		attempt_id: attempt(operation),
		tenant_id: state.tenant.id,
		authority: auth,
		purpose,
		request_digest: raw_hex_sha256(prompt.as_bytes()),
		payment,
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
		had_gateway_attempts: false,
		urgent_cancel: None,
		deferred_since: None,
		deferred_ids: BTreeSet::new(),
		deferred_urgent_count: 0,
		deferral_latency_ms: None,
		parting: None,
		orphaned_at: None,
		subscription_credential_generation: None,
		rejected_subscription_generation: None,
	};
	let mut turn = exchange.turn_of(auth, &open);
	add_recall(&mut turn, state, auth, told, goal, now)?;
	exchange.open = Some(open);
	exchange.save(state, auth)?;
	Ok(OpenOutcome::Turn(Box::new(turn)))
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
			isolation: state.isolation,
			gateway,
			task: &state.task(auth.task_id)?.task,
			run,
			authority: &auth,
		},
		now,
	)?)
}

/// Record a Scratch recovery summary in the External Agent's next prompt inputs.
pub(crate) fn note_scratch_recovered(
	state: &mut WorkspaceState,
	auth: RunAuthority,
	report: &aidash_domain::RecoveryReport,
	role: RunKind,
) -> Result<()> {
	let mut exchange = Exchange::load(state, auth)?;
	// H-R3-02: Reset `synced_turns` to the `through_step` of the checkpoint actually restored
	// on disk so an immediate Release checkpoint (e.g. pending PeerWait after a post-/complete
	// Worker crash) never overwrites the lost turn's gap with `completed_turns`.
	exchange.synced_turns = report
		.checkpoint
		.as_ref()
		.map_or(0, |copy| copy.through_step);
	exchange.parts.push(note(json!({
		"scratch_recovered": true,
		"summary": report.summary(role),
	})));
	exchange.save(state, auth)
}

fn record_not_isolated(
	state: &mut WorkspaceState,
	auth: RunAuthority,
	now: DateTime<Utc>,
) -> Result<()> {
	let run = state.admit(auth, now)?.clone();
	let label = state
		.engine(&run)
		.ok()
		.and_then(|engine| match engine {
			AgentEngine::ExternalAcp { harness, model, .. } => {
				Some(model.unwrap_or_else(|| harness.to_string()))
			}
			AgentEngine::InternalModel { .. } => None,
		})
		.unwrap_or_else(|| run.agent_id.clone());
	state.record_activity(
		auth.task_id,
		auth.run_id,
		NewActivity {
			kind: RunActivityKind::AcpTurnFinished,
			label,
			status: Some(format!(
				"failed: {}",
				ForbiddenReason::CredentialsNotIsolated
					.explain()
					.code()
					.as_str()
			)),
			started_at: now,
			finished_at: Some(now),
			usage: ActivityUsage::default(),
			payload: Map::new(),
		},
	)?;
	state.leave(auth, Leave::Failed, now)
}

/// Record a `credentials_not_isolated` refusal and end the Run without spinning the Worker.
pub(crate) async fn fail_not_isolated(
	outside: &mut OutsideTx,
	repo: &impl WorkspaceRepository,
	auth: RunAuthority,
) -> Result<()> {
	repo.transact_task(
		outside,
		auth.workspace_id,
		auth.task_id,
		move |state, now| record_not_isolated(state, auth, now),
	)
	.await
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
