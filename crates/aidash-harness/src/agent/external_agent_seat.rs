//! Host-driven direct execution of `RunTarget::ExternalAgent` seats over ACP
//! with zero wrapper Aidash LLM calls (ADR 0252 §1, §3).
use super::*;
use aidash_application::external_agent::observations::{
	AdapterFailureCode, SignalTranslation, WireObservation, to_external_agent_signal,
};
use aidash_domain::{
	external_agent::{
		AcpProfileKey, DispatchProof, ExternalAgentSignal, ExternalAgentSnapshot,
		ReconciliationChoice, SignalRecovery,
	},
	run_input::RunInput,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

const SEAT_CALL_PREFIX: &str = "external_agent_seat:";
const SEAT_TOOL_NAME: &str = "external_agent_seat";
const POLL_INTERVAL_SECS: i64 = 5;
const RATE_LIMIT_FALLBACK_SECS: i64 = 15;
const HELD_SEND_RETRY_SECS: i64 = 60;

/// Pure ADR 0252 §3 session continuation policy.
///
/// Reuses `continue_from_exchange` only within the same attempt and isolation
/// scope when cross-Pod session restore is verified. A `CorrectionRequest`,
/// retry attempt, changed item/request scope, or unverified restore starts a
/// fresh ACP session.
pub(super) fn select_continuation(
	attempt: &ExternalAgentSeatAttemptContext,
	prior_exchange: Option<Uuid>,
	prior_scope: Option<&str>,
	is_retry: bool,
) -> Option<Uuid> {
	if attempt.has_correction_request || is_retry || !attempt.session_continuation_supported {
		return None;
	}
	if attempt.continuation_scope.is_some() && attempt.continuation_scope.as_deref() != prior_scope
	{
		return None;
	}
	prior_exchange
}

/// Pure check identifying whether an ACP operation state is still in flight.
pub(super) fn is_active_state(state: &str) -> bool {
	matches!(
		state,
		"prepared"
			| "submitted"
			| "dispatching"
			| "starting"
			| "accepted"
			| "retiring"
			| "running"
			| "cancelling"
	)
}

/// Build the deterministic ACP prompt from the Task and this turn's own
/// ADR 0221 `Run Input` messages without invoking any Aidash model.
pub(super) fn build_seat_prompt(
	task: &Task,
	inputs: &[&RunInput],
	seat: &ExternalAgentSnapshot,
	attempt: &ExternalAgentSeatAttemptContext,
) -> (String, Vec<Uuid>) {
	let mut prompt = String::new();
	if !task.title.trim().is_empty() {
		prompt.push_str("# ");
		prompt.push_str(task.title.trim());
		prompt.push('\n');
	}
	if !task.description.trim().is_empty() {
		prompt.push('\n');
		prompt.push_str(task.description.trim());
		prompt.push('\n');
	}
	if let Some(goal) = task.goal.as_deref().filter(|g| !g.trim().is_empty()) {
		prompt.push_str("\nGoal:\n");
		prompt.push_str(goal.trim());
		prompt.push('\n');
	}
	if let Some(prefix) = attempt.output_prefix.as_deref() {
		prompt.push_str("\nWrite output files under: ");
		prompt.push_str(prefix);
		prompt.push('\n');
	}
	if !inputs.is_empty() {
		prompt.push_str("\n## Incoming Inputs\n");
		for input in inputs {
			prompt.push_str("\n- [seq ");
			prompt.push_str(&input.seq.to_string());
			prompt.push_str("] ");
			prompt.push_str(input.content.trim());
			prompt.push('\n');
		}
	}
	if prompt.trim().is_empty() {
		prompt.push_str(&format!(
			"Execute External Agent seat {}@{} on task {}.",
			seat.entry.id, seat.entry.version, task.id
		));
	}
	(
		prompt,
		inputs.iter().filter_map(|input| input.message_id).collect(),
	)
}

/// Extract a [`WireObservation`] from a settled External Agent operation result.
pub(super) fn wire_observation_from_result(
	operation_id: Uuid,
	state: &str,
	result: &Value,
	now: DateTime<Utc>,
) -> WireObservation {
	let status = result["status"].as_str().unwrap_or(state);
	let stop_reason = result["stop_reason"].as_str();
	let failure_code = match (state, status, stop_reason) {
		(_, "completed", _) => None,
		(_, "cancelled", _) => Some(AdapterFailureCode::CancelledBeforePrompt),
		(_, "authentication_required", _) => Some(AdapterFailureCode::AuthenticationRequired),
		(_, "anthropic_api_key_required" | "api_key_required", _) => {
			Some(AdapterFailureCode::ApiKeyRequired)
		}
		(_, "anthropic_api_key_rejected" | "api_key_rejected", _) => {
			Some(AdapterFailureCode::ApiKeyRejected)
		}
		(_, "allowance_exhausted", _) => Some(AdapterFailureCode::AllowanceExhausted),
		(_, "rate_limited", _) => Some(AdapterFailureCode::RateLimited),
		("uncertain", _, _) | (_, "uncertain", _) => Some(AdapterFailureCode::Disconnected),
		(_, _, Some(reason)) => Some(AdapterFailureCode::from_wire(reason)),
		(_, other, _) => Some(AdapterFailureCode::from_wire(other)),
	};
	let resets_at = result["allowance_resets_at"]
		.as_str()
		.and_then(|raw| DateTime::parse_from_rfc3339(raw).ok())
		.map(|dt| dt.with_timezone(&Utc));
	let retry_after = result["retry_after_secs"]
		.as_u64()
		.and_then(|secs| WireObservation::retry_after_from_secs(now, secs));
	let exchange_id = result["exchange_id"]
		.as_str()
		.and_then(|raw| Uuid::parse_str(raw).ok())
		.unwrap_or(operation_id);
	let session_id = result["session"].as_str().map(str::to_owned);
	let detail = result["message"]
		.as_str()
		.or_else(|| result["error"].as_str())
		.or_else(|| result["stop_reason"].as_str())
		.unwrap_or(status)
		.to_owned();
	let effective_profile_mode = result
		.get("effective_profile_mode")
		.and_then(|v| serde_json::from_value(v.clone()).ok());
	WireObservation {
		dispatch: DispatchProof::from_observation(result["prompt_queued"].as_bool()),
		failure_code,
		resets_at,
		retry_after,
		credential_generation: result["credential_generation"].as_u64(),
		exchange_id,
		session_id,
		detail,
		effective_profile_mode,
	}
}

/// What the asker reads. A turn may end without a word, for example after it only
/// wrote files, and an empty answer would leave the asker waiting.
fn response_text(result: &Value) -> String {
	let mut text = match result["response"].as_str().map(str::trim) {
		Some(text) if !text.is_empty() => text.to_owned(),
		_ => "The External Agent finished without a written answer.".into(),
	};
	// A person accepted the answer although its files are lost.
	if let Some(error) = unsaved_files(result) {
		text.push_str("\n\nThe files of this answer are not available. ");
		text.push_str(&error);
	}
	text
}

/// Why the files of a finished turn are not in the Task Layer. The answer may rest
/// on them, and running the prompt again could repeat what it already did.
fn unsaved_files(result: &Value) -> Option<String> {
	let error = result["artifacts_error"].as_str()?;
	Some(format!(
		"The External Agent's files were not all saved: {error}"
	))
}

/// The files of this one turn.
fn answer_files(result: &Value) -> Vec<String> {
	result["artifacts"]
		.as_array()
		.into_iter()
		.flatten()
		.filter_map(|file| file["path"].as_str().map(str::to_owned))
		.collect()
}

/// Send every failure whose prompt may have left the host to reconciliation.
///
/// Without this, a fenced sign-in failure would run again at once, and an
/// unclassified one would end the Run as an infrastructure failure, which a
/// Work Queue retries.
fn settle_only_proven_failures(
	translation: SignalTranslation,
	observation: &WireObservation,
	profile: AcpProfileKey,
) -> SignalTranslation {
	match translation {
		SignalTranslation::StaleCredentialGeneration {
			signal,
			replayability,
			..
		} if !replayability.is_safe() => SignalTranslation::Classified { signal },
		SignalTranslation::Unclassified {
			code,
			dispatch,
			detail,
		} if dispatch != DispatchProof::ProvenUnqueued => SignalTranslation::Classified {
			signal: ExternalAgentSignal::UnknownDisconnect {
				profile,
				exchange_id: observation.exchange_id,
				session_id: observation.session_id.clone(),
				detail: format!("{code}: {detail}"),
				dispatch,
			},
		},
		other => other,
	}
}

/// Whose work a turn does. Each Ask gets its own prompt, files, session and
/// answer, so one asker never receives what another one sent (ADR 0252 §3).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum SeatOrigin {
	/// The Task itself, a hand-off, and messages that belong to no Ask.
	Task,
	Ask(String),
}

/// The last finished turn for [`SeatOrigin::Task`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct TaskExchange {
	operation: Uuid,
	/// The scope a later turn has to share to continue this session.
	scope: Option<String>,
	/// The last input this session was given.
	seen: i64,
	/// The team has this answer.
	returned: bool,
}

/// How a turn whose job is settled ended.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum TurnEnd {
	/// The job's own response is the answer.
	Response,
	/// The asker gets this reason instead.
	CouldNot(String),
}

/// One turn of a direct seat, saved before its job is admitted.
///
/// The turn number, its inputs and its session are fixed here, so a worker that
/// stops between the admission and the next save rebuilds the same request and
/// finds the same Operation. A message that arrives later belongs to a later turn.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SeatTurn {
	turn: u64,
	origin: SeatOrigin,
	/// The inputs this turn sends, by sequence.
	inputs: Vec<i64>,
	/// The last input the Run looked at. It only keeps that input from waking the
	/// Run again; `inputs` decides what is sent.
	looked_at: i64,
	/// The exchange whose ACP session this turn continues.
	continue_from: Option<Uuid>,
	continuation_scope: Option<String>,
	/// An earlier session may already have done a part of this work.
	repeats: bool,
	/// The admitted job, once there is one.
	operation_id: Option<Uuid>,
	/// The job ended with a proof that its prompt was never sent, so the next
	/// wake starts a new turn without asking anyone.
	may_run_again: bool,
	/// The answered request about this turn's job. The Run applies the answer once
	/// its Work Queue item has a slot again.
	reconciled: Option<Uuid>,
	end: Option<TurnEnd>,
	/// The team took the latest answer and may ask again, so the Run stays.
	stays: bool,
	/// Deliveries the team held back. Each new try needs its own key.
	held_back: u32,
	/// Every Ask this Run saw, and whether it is answered.
	asks: BTreeMap<String, bool>,
	task: Option<TaskExchange>,
}

impl SeatTurn {
	fn key(&self, run: Uuid) -> String {
		format!("external-agent-seat:{run}:{}", self.turn)
	}

	fn answer_key(&self, operation: Uuid) -> String {
		format!("external-agent-seat-answer:{operation}:{}", self.held_back)
	}

	fn answered(&self, id: &str) -> bool {
		self.asks.get(id) == Some(&true)
	}

	fn operation(&self) -> Result<Uuid> {
		self.operation_id
			.ok_or_else(|| Error::Invalid("External Agent turn has no operation".into()))
	}

	fn state(&self, run: &Run) -> Result<Box<ToolCallState>> {
		Ok(Box::new(ToolCallState {
			response: aidash_domain::provider::ModelResponse {
				tool_calls: vec![aidash_domain::provider::ToolCall {
					id: format!("{SEAT_CALL_PREFIX}{}", self.turn),
					name: SEAT_TOOL_NAME.into(),
					arguments: serde_json::to_value(self)?,
				}],
				usage_complete: true,
				..Default::default()
			},
			response_epoch: response_epoch(run.revision, run.step),
			included_input_seq: self.looked_at,
			..Default::default()
		}))
	}

	/// A turn that cannot be read is refused. Guessing a number could send an
	/// already sent prompt again.
	fn of(state: &ToolCallState) -> Result<Self> {
		let call = state
			.response
			.tool_calls
			.first()
			.filter(|call| call.name == SEAT_TOOL_NAME)
			.ok_or_else(|| Error::Invalid("External Agent seat has no saved turn".into()))?;
		Ok(serde_json::from_value(call.arguments.clone())?)
	}

	fn next(&self) -> TurnStep {
		match self.operation_id {
			_ if self.end.is_some() => TurnStep::Finish,
			None => TurnStep::Dispatch,
			Some(_) if self.may_run_again => TurnStep::Repeat,
			Some(operation) => TurnStep::Observe(operation),
		}
	}
}

/// What a saved turn needs next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TurnStep {
	/// No job is known: admit it, or find the one a stopped worker admitted.
	Dispatch,
	/// A job is known and how it ended is not settled.
	Observe(Uuid),
	/// The job never sent its prompt: do the same work in a new turn.
	Repeat,
	/// The job is settled: deliver what is not delivered yet, then look for work.
	Finish,
}

/// Which work `input` belongs to. Only the host's key decides, so nothing a
/// Participant writes can put text or files into someone else's Ask.
fn origin_of(input: &RunInput) -> SeatOrigin {
	input
		.ask_request()
		.map_or(SeatOrigin::Task, SeatOrigin::Ask)
}

/// What waits for the seat at one moment.
struct Survey {
	/// Read before `inputs`: an Ask and its input commit together.
	work: ExternalAgentSeatWork,
	/// [`SeatTurn::asks`], with the Asks that arrived since.
	asks: BTreeMap<String, bool>,
	inputs: Vec<RunInput>,
}

impl Survey {
	fn new(work: ExternalAgentSeatWork, inputs: Vec<RunInput>, last: Option<&SeatTurn>) -> Self {
		let mut asks = last.map(|turn| turn.asks.clone()).unwrap_or_default();
		for id in &work.open_requests {
			asks.entry(id.clone()).or_insert(false);
		}
		Self { work, asks, inputs }
	}

	fn looked_at(&self, observed: i64) -> i64 {
		self.inputs
			.iter()
			.map(|input| input.seq)
			.fold(observed, i64::max)
	}

	fn is_open(&self, id: &str) -> bool {
		self.work.open_requests.contains(id) && self.asks.get(id) != Some(&true)
	}

	/// Whether an open Ask still waits. When [`Self::next`] finds no work, its text
	/// is not here yet, for example until it is sent again to a replacement Run.
	fn waits_for_an_ask(&self) -> bool {
		self.work.open_requests.iter().any(|id| self.is_open(id))
	}

	/// The inputs of `origin` after `seen`.
	fn inputs_of(&self, origin: &SeatOrigin, seen: i64) -> impl Iterator<Item = &RunInput> {
		self.inputs
			.iter()
			.filter(move |input| input.seq > seen && origin_of(input) == *origin)
	}

	/// The work to do next. Asks go first, oldest first, because an asker waits.
	fn next(&self, last: Option<&SeatTurn>) -> Option<SeatOrigin> {
		let mut asked = false;
		for input in &self.inputs {
			let SeatOrigin::Ask(id) = origin_of(input) else {
				continue;
			};
			asked = true;
			if self.is_open(&id) {
				return Some(SeatOrigin::Ask(id));
			}
		}
		let wanted = match last.and_then(|turn| turn.task.as_ref()) {
			Some(task) => self
				.inputs_of(&SeatOrigin::Task, task.seen)
				.any(RunInput::wakes_team),
			// A seat that was only ever asked has no work of its own.
			None => {
				self.work.unkeyed
					|| (!asked && self.asks.is_empty())
					|| self
						.inputs_of(&SeatOrigin::Task, 0)
						.any(RunInput::wakes_team)
			}
		};
		wanted.then_some(SeatOrigin::Task)
	}
}

/// The step's fixed collaborators, so each helper names only what it decides.
struct SeatStep<'a> {
	token: Uuid,
	guard: Option<&'a dyn ExecutionAuthority>,
	home: &'a dyn ExecutionHome,
	entry: &'a aidash_domain::registry::Entry,
	seat: &'a ExternalAgentSnapshot,
}

impl Executor<'_> {
	/// Execute one worker step for a direct External Agent seat without
	/// invoking any Aidash LLM model.
	#[allow(clippy::too_many_arguments)]
	pub(super) async fn advance_external_agent_seat(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &mut Run,
		token: Uuid,
		guard: Option<&dyn ExecutionAuthority>,
		home: &dyn ExecutionHome,
		entry: &aidash_domain::registry::Entry,
		seat: &ExternalAgentSnapshot,
	) -> Result<()> {
		if entry.kind != "external_agent"
			|| entry.id != seat.entry.id
			|| entry.version != seat.entry.version
		{
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::AuthorityChanged,
			));
		}
		let step = SeatStep {
			token,
			guard,
			home,
			entry,
			seat,
		};
		match run.state.clone() {
			RunState::Ready(_) => self.begin_seat(outside, run, &step).await,
			RunState::ToolCall(state) => self.continue_seat_turn(outside, run, &step, &state).await,
			RunState::Waiting(waiting) => match *waiting {
				// The wake is only a hint: `begin_seat` reads every parent again.
				WaitingState::Dependencies { .. } => self.begin_seat(outside, run, &step).await,
				WaitingState::Operation { resume, .. }
				| WaitingState::ExternalAgentAllowance { resume, .. } => {
					self.continue_seat_turn(outside, run, &step, &resume).await
				}
				WaitingState::ProfileHold {
					hold_id,
					hold_generation,
					resume,
					..
				} => {
					let turn = SeatTurn::of(&resume)?;
					match self
						.environment
						.external_agent_seat_hold(outside, run, hold_id, hold_generation)
						.await?
					{
						ExternalAgentSeatHoldState::Open => {
							self.environment
								.store()
								.save_run(run, token, RunEventKind::WaitingForProfileHold)
								.await
						}
						ExternalAgentSeatHoldState::Released => {
							self.repeat_turn(outside, run, &step, &turn).await
						}
						ExternalAgentSeatHoldState::Declined { reason } => {
							self.refuse_seat(outside, run, &step, reason).await
						}
					}
				}
				WaitingState::Reconciliation {
					request_id, resume, ..
				} => {
					let turn = SeatTurn::of(&resume)?;
					self.apply_reconciliation(outside, run, &step, turn, request_id)
						.await
				}
				WaitingState::TaskWait {
					cursor,
					resume: ResumeState::Ready(ready),
					..
				} => {
					if run.recovery.team_wait && !self.seat_was_called(outside, run).await? {
						return self
							.stay(outside, run, &step, cursor, ResumeState::Ready(ready))
							.await;
					}
					self.begin_seat(outside, run, &step).await
				}
				WaitingState::CompletionReview { review_id, resume } => {
					self.resume_completion_review(outside, home, run, token, review_id, resume)
						.await
				}
				// A reconciliation turn is ready but its new Stint must open
				// before dispatch. Timer wakes themselves do not open Stints.
				WaitingState::Timer {
					resume: ResumeState::ToolCall(state),
					..
				} if SeatTurn::of(&state)?.next() == TurnStep::Dispatch => {
					run.state = RunState::ToolCall(state);
					self.environment
						.store()
						.save_run(run, token, RunEventKind::ExternalAgentTurnPrepared)
						.await
				}
				WaitingState::Human {
					resume: ResumeState::ToolCall(state),
					..
				} => {
					// The result was already returned before the Home refusal.
					// Survey new Asks without dispatching or returning that turn again.
					let turn = SeatTurn::of(&state)?;
					self.advance_seat(outside, run, &step, Some(turn)).await
				}
				WaitingState::Timer { resume, .. }
				| WaitingState::Outage { resume, .. }
				| WaitingState::Human { resume, .. }
				| WaitingState::TaskWait { resume, .. } => match resume {
					ResumeState::Ready(_) => self.begin_seat(outside, run, &step).await,
					ResumeState::ToolCall(state) => {
						self.continue_seat_turn(outside, run, &step, &state).await
					}
					ResumeState::Thinking(_) => Err(no_model_turn()),
				},
				WaitingState::Approval { .. } => Err(Error::Invalid(
					"External Agent seat has no call to approve".into(),
				)),
				WaitingState::FailureDelivery { .. } | WaitingState::Settle { .. } => Err(
					Error::Invalid("ending run requires terminal or Card Writer handling".into()),
				),
			},
			RunState::Thinking(_) => Err(no_model_turn()),
			RunState::Completed(_) | RunState::Failed(_) | RunState::Cancelled(_) => {
				Err(Error::Conflict("run is not executable".into()))
			}
		}
	}

	/// Go on as a person decided, once the item of a Work Queue seat has a slot.
	async fn apply_reconciliation(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &mut Run,
		step: &SeatStep<'_>,
		mut turn: SeatTurn,
		request_id: Uuid,
	) -> Result<()> {
		let store = self.environment.store();
		if let Some(guard) = step.guard {
			guard.human_read(outside, request_id).await?;
		}
		let Some(answer) = step
			.home
			.human_request_by_id(outside, request_id)
			.await?
			.response
		else {
			return store
				.save_run(run, step.token, RunEventKind::WaitingForReconciliation)
				.await;
		};
		let choice = ReconciliationChoice::from_response(&answer)?;
		let reason = "A person ended this External Agent turn because its result was uncertain.";
		// Ending the Run needs no slot.
		if choice == ReconciliationChoice::Fail && turn.origin == SeatOrigin::Task {
			return self.refuse_seat(outside, run, step, reason.into()).await;
		}
		if !self
			.environment
			.external_agent_seat_reconciled(outside, run, request_id)
			.await?
		{
			turn.reconciled = Some(request_id);
			run.state = RunState::Waiting(Box::new(WaitingState::Timer {
				wake_at: Utc::now() + chrono::Duration::seconds(POLL_INTERVAL_SECS),
				resume: ResumeState::ToolCall(turn.state(run)?),
			}));
			return store
				.save_run(run, step.token, RunEventKind::WaitingForQueueSlot)
				.await;
		}
		turn.reconciled = None;
		match choice {
			ReconciliationChoice::Retry => self.repeat_turn(outside, run, step, &turn).await,
			ReconciliationChoice::AcceptPartial => {
				turn.end = Some(TurnEnd::Response);
				self.finish_turn(outside, run, step, turn).await
			}
			ReconciliationChoice::Fail => {
				// Only this Ask fails. The others keep their answers.
				turn.end = Some(TurnEnd::CouldNot(reason.into()));
				self.finish_turn(outside, run, step, turn).await
			}
		}
	}

	/// Check the parents, claim the Task and fix the first turn.
	async fn begin_seat(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &mut Run,
		step: &SeatStep<'_>,
	) -> Result<()> {
		let task = step.home.task(outside).await?;
		let mut waiting = false;
		for id in &task.dependencies {
			let dependency: Task = serde_json::from_value(
				step.home
					.read_record(outside, "task", &id.to_string())
					.await?,
			)?;
			if matches!(
				dependency.status,
				TaskStatus::Failed | TaskStatus::Cancelled | TaskStatus::Abandoned
			) {
				return Err(Error::Invalid(format!(
					"dependency {} is {}",
					dependency.id, dependency.status
				)));
			}
			waiting |= dependency.status != TaskStatus::Completed;
		}
		if waiting {
			run.state = RunState::Waiting(Box::new(WaitingState::Dependencies {
				wake_at: Utc::now() + chrono::Duration::seconds(2),
				resume: ReadyState {},
			}));
			timings::outcome("waiting_for_dependencies");
			return self
				.environment
				.store()
				.save_run(run, step.token, RunEventKind::Waiting)
				.await;
		}
		step.home.claim(outside, &task, step.entry).await?;
		step.home.transition(outside, TaskStatus::Running).await?;
		self.advance_seat(outside, run, step, None).await
	}

	async fn survey(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
		last: Option<&SeatTurn>,
	) -> Result<Survey> {
		let work = self
			.environment
			.external_agent_seat_work(outside, run)
			.await?;
		let inputs = self.environment.store().run_inputs(outside, run.id).await?;
		Ok(Survey::new(work, inputs, last))
	}

	/// Whether a member that was never asked got something since it was parked.
	async fn seat_was_called(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
	) -> Result<bool> {
		let inputs = self.environment.store().run_inputs(outside, run.id).await?;
		Ok(inputs
			.iter()
			.any(|input| input.seq > run.observed_input_seq && input.wakes_team()))
	}

	/// Start the next turn, or deliver the Task's answer and end or wait.
	async fn advance_seat(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &mut Run,
		step: &SeatStep<'_>,
		last: Option<SeatTurn>,
	) -> Result<()> {
		let survey = self.survey(outside, run, last.as_ref()).await?;
		if let Some(origin) = survey.next(last.as_ref()) {
			return self
				.start_turn(outside, run, step, last.as_ref(), origin, &survey, false)
				.await;
		}
		run.observed_input_seq = survey.looked_at(run.observed_input_seq);
		let expects_ask = survey.waits_for_an_ask();
		let Some(mut turn) = last else {
			if expects_ask {
				let cursor = run.recovery.thread_event_cursor.unwrap_or(0);
				let resume = ResumeState::Ready(ReadyState {});
				return self.stay(outside, run, step, cursor, resume).await;
			}
			// The Ask that woke this seat was withdrawn before the seat could start.
			return self
				.complete_seat(
					outside,
					run,
					step,
					None,
					"Nothing waited for this seat.".into(),
				)
				.await;
		};
		turn.looked_at = run.observed_input_seq;
		if let Some(task) = turn.task.clone().filter(|task| !task.returned) {
			match self
				.send_answer(
					outside,
					run,
					step,
					&turn,
					task.operation,
					None,
					&TurnEnd::Response,
				)
				.await?
			{
				ExternalAgentSeatReturned::Held => {
					return self.wait_to_send(run, step, turn).await;
				}
				returned => {
					turn.stays = returned == ExternalAgentSeatReturned::Waiting;
					turn.task = Some(TaskExchange {
						returned: true,
						..task
					});
				}
			}
		}
		if turn.stays || expects_ask {
			let cursor = run.recovery.thread_event_cursor.unwrap_or(0);
			let resume = ResumeState::ToolCall(turn.state(run)?);
			return self.stay(outside, run, step, cursor, resume).await;
		}
		let text = self.closing_text(outside, run, &turn).await?;
		self.complete_seat(outside, run, step, Some(turn), text)
			.await
	}

	/// Wait for the team. Its next Ask, a correction or the end of its work wakes
	/// the Run, which keeps its answered Asks and the Task's session.
	async fn stay(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &mut Run,
		step: &SeatStep<'_>,
		cursor: i64,
		resume: ResumeState,
	) -> Result<()> {
		let store = self.environment.store();
		run.recovery.team_wait = true;
		run.recovery.team_tasks.clear();
		// Nothing in the Thread is work for a seat. Its work arrives as input, so
		// the events that woke it are only passed over.
		let filter = WaitFilter::from_recovery(&run.recovery);
		let cursor = store
			.wait_events(outside, run, cursor, &filter)
			.await?
			.next_cursor;
		run.recovery.thread_event_cursor = Some(cursor);
		let event = enter_task_wait(
			run,
			TaskWaitEntry {
				wake_at: Utc::now() + BoundedWaitSeconds::TEAM_CEILING.duration(),
				cursor,
				resume,
				cause: TaskWaitCause::TeamStillOut,
			},
		)?;
		store.save_run(run, step.token, event).await
	}

	/// Fix and save the turn after `last`. The next step admits its job.
	#[allow(clippy::too_many_arguments)] // The outside-transaction capability joins existing parameters.
	async fn start_turn(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &mut Run,
		step: &SeatStep<'_>,
		last: Option<&SeatTurn>,
		origin: SeatOrigin,
		survey: &Survey,
		is_retry: bool,
	) -> Result<()> {
		run.state = self
			.prepare_turn(outside, run, step.home, last, origin, survey, is_retry)
			.await?;
		self.environment
			.store()
			.save_run(run, step.token, RunEventKind::ExternalAgentTurnPrepared)
			.await
	}

	/// A returned completion revises the Task itself, even if the last
	/// exchange answered an Ask. Never send review data to an Ask session.
	pub(super) async fn revise_seat(
		&self,
		outside: &mut aidash_application::OutsideTx,
		home: &dyn ExecutionHome,
		run: &mut Run,
	) -> Result<RunState> {
		let last = match &run.state {
			RunState::ToolCall(state) => Some(SeatTurn::of(state)?),
			RunState::Ready(_) => None,
			_ => {
				return Err(Error::Invalid(
					"missing External Agent completion turn".into(),
				));
			}
		};
		let survey = self.survey(outside, run, last.as_ref()).await?;
		self.prepare_turn(
			outside,
			run,
			home,
			last.as_ref(),
			SeatOrigin::Task,
			&survey,
			true,
		)
		.await
	}

	#[allow(clippy::too_many_arguments)] // The outside-transaction capability joins existing parameters.
	async fn prepare_turn(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &mut Run,
		home: &dyn ExecutionHome,
		last: Option<&SeatTurn>,
		origin: SeatOrigin,
		survey: &Survey,
		is_retry: bool,
	) -> Result<RunState> {
		let task = home.task(outside).await?;
		let attempt = self
			.environment
			.external_agent_seat_attempt_context(outside, run, &task)
			.await?;
		let exchange = last.and_then(|turn| turn.task.as_ref());
		// Only the Task's own work continues a session. An Ask always gets a new one.
		let continued = exchange.filter(|_| origin == SeatOrigin::Task);
		let continue_from = select_continuation(
			&attempt,
			continued.map(|exchange| exchange.operation),
			continued.and_then(|exchange| exchange.scope.as_deref()),
			is_retry,
		);
		// A new session knows nothing of the earlier ones, so it gets every input of
		// its work again. A continued session gets only what it has not seen.
		let seen = continued
			.filter(|_| continue_from.is_some())
			.map_or(0, |exchange| exchange.seen);
		let turn = SeatTurn {
			turn: last.map_or(1, |last| last.turn.saturating_add(1)),
			inputs: survey
				.inputs_of(&origin, seen)
				.map(|input| input.seq)
				.collect(),
			looked_at: survey.looked_at(run.observed_input_seq),
			repeats: is_retry || continued.is_some() && continue_from.is_none(),
			continue_from,
			continuation_scope: attempt.continuation_scope,
			operation_id: None,
			may_run_again: false,
			reconciled: None,
			end: None,
			stays: false,
			held_back: 0,
			asks: survey.asks.clone(),
			task: exchange.cloned(),
			origin,
		};
		run.recovery.team_wait = false;
		run.recovery.team_tasks.clear();
		Ok(RunState::ToolCall(turn.state(run)?))
	}

	/// Do the work of `turn` again, unless its asker no longer waits.
	async fn repeat_turn(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &mut Run,
		step: &SeatStep<'_>,
		turn: &SeatTurn,
	) -> Result<()> {
		let survey = self.survey(outside, run, Some(turn)).await?;
		if matches!(&turn.origin, SeatOrigin::Ask(id) if !survey.is_open(id)) {
			return self
				.advance_seat(outside, run, step, Some(turn.clone()))
				.await;
		}
		self.start_turn(
			outside,
			run,
			step,
			Some(turn),
			turn.origin.clone(),
			&survey,
			true,
		)
		.await
	}

	async fn continue_seat_turn(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &mut Run,
		step: &SeatStep<'_>,
		state: &ToolCallState,
	) -> Result<()> {
		let mut turn = SeatTurn::of(state)?;
		if let Some(request) = turn.reconciled {
			return self
				.apply_reconciliation(outside, run, step, turn, request)
				.await;
		}
		let status = match turn.next() {
			TurnStep::Finish => return self.finish_turn(outside, run, step, turn).await,
			TurnStep::Repeat => return self.repeat_turn(outside, run, step, &turn).await,
			TurnStep::Observe(operation) => {
				self.environment
					.poll_external_agent_seat_job(outside, run, operation)
					.await?
			}
			TurnStep::Dispatch => self.dispatch_seat_turn(outside, run, step, &turn).await?,
		};
		turn.operation_id = Some(status.operation_id);
		if is_active_state(&status.state) {
			let store = self.environment.store();
			// An input that arrives during the job waits for a later turn, so it must
			// not wake the Run again and again until the job ends.
			turn.looked_at = store
				.run_inputs(outside, run.id)
				.await?
				.iter()
				.map(|input| input.seq)
				.fold(turn.looked_at, i64::max);
			run.state = RunState::Waiting(Box::new(WaitingState::Operation {
				operation_id: status.operation_id,
				wake_at: Utc::now() + chrono::Duration::seconds(POLL_INTERVAL_SECS),
				resume: turn.state(run)?,
			}));
			return store
				.save_run(run, step.token, RunEventKind::WaitingForOperation)
				.await;
		}
		self.settle_seat_job(outside, run, step, turn, status).await
	}

	async fn dispatch_seat_turn(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
		step: &SeatStep<'_>,
		turn: &SeatTurn,
	) -> Result<ExternalAgentSeatJobStatus> {
		let task = step.home.task(outside).await?;
		let inputs = self.environment.store().run_inputs(outside, run.id).await?;
		let sent: Vec<&RunInput> = inputs
			.iter()
			.filter(|input| turn.inputs.contains(&input.seq))
			.collect();
		if sent.len() != turn.inputs.len() {
			return Err(Error::Invalid(
				"an input of this External Agent turn is missing".into(),
			));
		}
		let attempt = self
			.environment
			.external_agent_seat_attempt_context(outside, run, &task)
			.await?;
		let (mut prompt, input_messages) = build_seat_prompt(&task, &sent, step.seat, &attempt);
		if matches!(turn.origin, SeatOrigin::Ask(_)) {
			prompt
				.push_str("\nAnswer only this request. Your reply is sent to the one who asked.\n");
		}
		if matches!(turn.origin, SeatOrigin::Task)
			&& let Some(feedback) = completion_review::feedback(run)
		{
			prompt.push_str(
				"\nRevise the existing deliverables using the following feedback (quoted JSON):\n",
			);
			prompt.push_str(&serde_json::to_string(feedback)?);
			prompt.push('\n');
		}
		if turn.repeats {
			prompt.push_str(
				"\nAn earlier session may already have worked on this Task. Check the existing files before you start.\n",
			);
		}
		self.environment
			.submit_external_agent_seat_job(
				outside,
				run,
				ExternalAgentSeatJobRequest {
					seat: step.seat.clone(),
					idempotency_key: turn.key(run.id),
					prompt,
					continue_from_exchange: turn.continue_from,
					input_messages,
					output_prefix: attempt.output_prefix,
				},
			)
			.await
	}

	/// Deliver an Ask's answer or keep the Task's, then go on.
	async fn finish_turn(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &mut Run,
		step: &SeatStep<'_>,
		mut turn: SeatTurn,
	) -> Result<()> {
		let operation = turn.operation()?;
		match turn.origin.clone() {
			SeatOrigin::Ask(id) if !turn.answered(&id) => {
				let end = turn.end.clone().unwrap_or(TurnEnd::Response);
				let returned = self
					.send_answer(outside, run, step, &turn, operation, Some(id.clone()), &end)
					.await?;
				match returned {
					ExternalAgentSeatReturned::Held => {
						return self.wait_to_send(run, step, turn).await;
					}
					ExternalAgentSeatReturned::Refused => {
						let work = self
							.environment
							.external_agent_seat_work(outside, run)
							.await?;
						if work.open_requests.contains(&id) {
							let reason =
								"The team did not accept the External Agent's answer to a request.";
							return self.refuse_seat(outside, run, step, reason.into()).await;
						}
						// The Ask was withdrawn: nobody waits for this answer.
					}
					ExternalAgentSeatReturned::Waiting => turn.stays = true,
					ExternalAgentSeatReturned::Delivered => turn.stays = false,
				}
				turn.asks.insert(id, true);
			}
			SeatOrigin::Task
				if turn
					.task
					.as_ref()
					.is_none_or(|task| task.operation != operation) =>
			{
				let earlier = turn.task.as_ref().map_or(0, |task| task.seen);
				turn.task = Some(TaskExchange {
					operation,
					scope: turn.continuation_scope.clone(),
					seen: turn.inputs.last().copied().unwrap_or(0).max(earlier),
					returned: false,
				});
			}
			_ => {}
		}
		self.advance_seat(outside, run, step, Some(turn)).await
	}

	#[allow(clippy::too_many_arguments)]
	async fn send_answer(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
		step: &SeatStep<'_>,
		turn: &SeatTurn,
		operation: Uuid,
		request_id: Option<String>,
		end: &TurnEnd,
	) -> Result<ExternalAgentSeatReturned> {
		let (text, files) = match end {
			TurnEnd::CouldNot(reason) => (reason.clone(), Vec::new()),
			TurnEnd::Response => {
				let result = self
					.environment
					.poll_external_agent_seat_job(outside, run, operation)
					.await?
					.result;
				let mut files = answer_files(&result);
				if !files.is_empty() {
					let task = step.home.task(outside).await?;
					let attempt = self
						.environment
						.external_agent_seat_attempt_context(outside, run, &task)
						.await?;
					// The item already owns what is in its output folder.
					if attempt.output_prefix.is_some() {
						files.clear();
					}
				}
				(response_text(&result), files)
			}
		};
		self.environment
			.external_agent_seat_return(
				outside,
				run,
				ExternalAgentSeatReturn {
					request_id,
					text,
					files,
					idempotency_key: turn.answer_key(operation),
				},
			)
			.await
	}

	/// The team holds sends back for now. Try again later, under a new key because
	/// the refusal is stored under this one.
	async fn wait_to_send(
		&self,
		run: &mut Run,
		step: &SeatStep<'_>,
		mut turn: SeatTurn,
	) -> Result<()> {
		turn.held_back = turn.held_back.saturating_add(1);
		run.state = RunState::Waiting(Box::new(WaitingState::Timer {
			wake_at: Utc::now() + chrono::Duration::seconds(HELD_SEND_RETRY_SECS),
			resume: ResumeState::ToolCall(turn.state(run)?),
		}));
		self.environment
			.store()
			.save_run(run, step.token, RunEventKind::WaitingToSend)
			.await
	}

	/// The Task's result. It shows no Ask's answer next to another one's.
	async fn closing_text(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
		turn: &SeatTurn,
	) -> Result<String> {
		let only_ask = turn.asks.len() == 1 && turn.end == Some(TurnEnd::Response);
		let operation = match &turn.task {
			Some(task) => Some(task.operation),
			None if only_ask => turn.operation_id,
			None => None,
		};
		let Some(operation) = operation else {
			let answered = turn.asks.values().filter(|answered| **answered).count();
			return Ok(format!("The seat answered {answered} requests."));
		};
		let status = self
			.environment
			.poll_external_agent_seat_job(outside, run, operation)
			.await?;
		Ok(response_text(&status.result))
	}

	async fn complete_seat(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &mut Run,
		step: &SeatStep<'_>,
		turn: Option<SeatTurn>,
		text: String,
	) -> Result<()> {
		let key = run.completion_key();
		let mut completion =
			aidash_domain::deliverable::Completion::new(run.task_id, &key, text, None);
		self.environment
			.collect_deliverable(outside, run, &mut completion, &[])
			.await?;
		if let Some(guard) = step.guard {
			guard
				.action(outside, "task.complete", "task", run.task_id)
				.await?;
		}
		// The prior operation may have finished from a wait. Preserve the
		// settled exchange and its answered Asks, not the polling state.
		run.state = match &turn {
			Some(turn) => RunState::ToolCall(turn.state(run)?),
			None => RunState::Ready(ReadyState {}),
		};
		if !self
			.prepare_before_complete(outside, step.home, run, step.token, &completion)
			.await?
		{
			return Ok(());
		}
		match step.home.complete(outside, &key, &completion, &[]).await {
			Ok(_) => {}
			// The Card Writer ends this Run; the worker no longer holds it.
			Err(Error::Settling) => return Ok(()),
			Err(Error::UnresolvedChildren) => {
				if let Some(guard) = step.guard {
					guard
						.action(outside, "human.request", "run", run.id)
						.await?;
				}
				let resume = match turn {
					Some(turn) => ResumeState::ToolCall(turn.state(run)?),
					None => ResumeState::Ready(ReadyState {}),
				};
				let request_key = format!("{}:{}:seat_children", run.id, run.step);
				let prompt = "Resolve outstanding subtasks and answer to retry seat completion, or cancel the parent Task.";
				let request = step
					.home
					.human_request(outside, run, "INFORMATION_REQUEST", prompt, &request_key)
					.await?;
				run.state = RunState::Waiting(Box::new(WaitingState::Human {
					request_id: request.id,
					answer_by: None,
					resume,
				}));
				run.step += 1;
				return self
					.environment
					.store()
					.save_run(run, step.token, RunEventKind::Waiting)
					.await;
			}
			Err(
				error @ (Error::Conflict(_) | Error::Domain(aidash_domain::Error::Conflict(_))),
			) => {
				// Another Ask may have arrived since the survey.
				let survey = self.survey(outside, run, turn.as_ref()).await?;
				let Some(origin) = survey.next(turn.as_ref()) else {
					return Err(error);
				};
				return self
					.start_turn(outside, run, step, turn.as_ref(), origin, &survey, false)
					.await;
			}
			Err(error) => return Err(error),
		}
		run.state = RunState::Completed(TerminalState {});
		timings::outcome("external_agent_seat_completed");
		self.environment
			.store()
			.save_run(run, step.token, RunEventKind::Completed)
			.await
	}

	/// End the Task as `could_not`. A person decided this, so nothing retries it.
	async fn refuse_seat(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &mut Run,
		step: &SeatStep<'_>,
		reason: String,
	) -> Result<()> {
		let (key, completion) = refusal(run, reason);
		self.fail_seat(outside, run, step, &key, &completion).await
	}

	async fn fail_seat(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &mut Run,
		step: &SeatStep<'_>,
		key: &str,
		completion: &aidash_domain::deliverable::Completion,
	) -> Result<()> {
		if let Some(guard) = step.guard {
			guard
				.action(outside, "task.complete", "task", run.task_id)
				.await?;
		}
		match step.home.complete(outside, key, completion, &[]).await {
			// The Card Writer ends this Run; the worker no longer holds it.
			Err(Error::Settling) => return Ok(()),
			ended => ended?,
		};
		run.state = RunState::Failed(TerminalState {});
		self.environment
			.store()
			.save_run(run, step.token, RunEventKind::Failed)
			.await
	}

	async fn settle_seat_job(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &mut Run,
		step: &SeatStep<'_>,
		mut turn: SeatTurn,
		status: ExternalAgentSeatJobStatus,
	) -> Result<()> {
		let store = self.environment.store();
		let now = Utc::now();
		let completed = status.state == "completed" && status.result["status"] == "completed";
		let unsaved = unsaved_files(&status.result).filter(|_| completed);
		if completed && unsaved.is_none() {
			turn.end = Some(TurnEnd::Response);
			return self.finish_turn(outside, run, step, turn).await;
		}
		if status.result["prompt_queued"] == false {
			// This turn's own job drove the account's sign-in.
			if status.result["status"] == "authenticated" {
				return self.repeat_turn(outside, run, step, &turn).await;
			}
			if status.result["sign_in_outcome"] == "declined" {
				let reason = "The requester declined the External Agent sign-in.";
				let (key, mut completion) = refusal(run, reason.into());
				// A Work Queue must not take this for a failure of the item's work.
				completion.external_agent_signal = Some(ExternalAgentSignal::SignInDeclined {
					profile: status.profile,
					reason: reason.into(),
					dispatch: DispatchProof::ProvenUnqueued,
				});
				return self.fail_seat(outside, run, step, &key, &completion).await;
			}
		}
		let obs =
			wire_observation_from_result(status.operation_id, &status.state, &status.result, now);
		let translation = match unsaved {
			// The prompt is done, so a person decides about the lost files.
			Some(detail) => SignalTranslation::Classified {
				signal: ExternalAgentSignal::UnknownDisconnect {
					profile: status.profile.clone(),
					exchange_id: obs.exchange_id,
					session_id: obs.session_id.clone(),
					detail,
					dispatch: DispatchProof::Queued,
				},
			},
			None => to_external_agent_signal(
				&obs,
				status.profile.clone(),
				status.credential_generation,
				status.secret_scope,
			),
		};
		let signal = match settle_only_proven_failures(translation, &obs, status.profile) {
			SignalTranslation::CancelledBeforePrompt => {
				let delivered = self
					.environment
					.transition_terminal_run_messages(outside, run, TaskStatus::Cancelled)
					.await?;
				let event = super::apply_terminal_delivery(run, delivered)?;
				return store.save_run(run, step.token, event).await;
			}
			// The prompt was never sent (`settle_only_proven_failures`), and the
			// profile has newer credentials: no sign-in is needed (ADR 0252 §5).
			SignalTranslation::StaleCredentialGeneration { .. } => {
				return self.repeat_turn(outside, run, step, &turn).await;
			}
			SignalTranslation::Classified { signal } => signal,
			SignalTranslation::Unclassified { code, detail, .. } => {
				return Err(Error::Invalid(format!(
					"External Agent seat {}@{} failed ({code}): {detail}",
					step.seat.entry.id, step.seat.entry.version
				)));
			}
			SignalTranslation::None => {
				return Err(Error::Invalid(format!(
					"External Agent seat {}@{} ended with unexpected state {}",
					step.seat.entry.id, step.seat.entry.version, status.state
				)));
			}
		};
		let recovery = signal.recovery();
		let task = step.home.task(outside).await?;
		let attempt = self
			.environment
			.external_agent_seat_attempt_context(outside, run, &task)
			.await?;
		// A provider's back-off is no failure of the item, so the seat waits for it in
		// its own Run. A disconnect of a queue item uses up one of its attempts.
		if recovery == SignalRecovery::Retry
			&& (!attempt.is_work_queue_item
				|| matches!(signal, ExternalAgentSignal::RateLimited { .. }))
		{
			let wake_at = match &signal {
				ExternalAgentSignal::RateLimited {
					retry_after: Some(at),
					..
				} => *at,
				_ => now + chrono::Duration::seconds(RATE_LIMIT_FALLBACK_SECS),
			};
			turn.may_run_again = true;
			// A Timer, because a new input must not end a provider's back-off early.
			run.state = RunState::Waiting(Box::new(WaitingState::Timer {
				wake_at,
				resume: ResumeState::ToolCall(turn.state(run)?),
			}));
			return store
				.save_run(run, step.token, RunEventKind::WaitingForExternalAgentRetry)
				.await;
		}
		match self
			.environment
			.handle_external_agent_seat_signal(
				outside,
				run,
				status.operation_id,
				&signal,
				recovery == SignalRecovery::Reconcile,
			)
			.await?
		{
			ExternalAgentSeatHoldOutcome::StaleGeneration => {
				self.repeat_turn(outside, run, step, &turn).await
			}
			ExternalAgentSeatHoldOutcome::ProfileHold {
				hold_id,
				hold_generation,
				hold,
			} => {
				run.state = RunState::Waiting(Box::new(WaitingState::ProfileHold {
					hold_id,
					hold_generation,
					hold,
					resume: turn.state(run)?,
				}));
				store
					.save_run(run, step.token, RunEventKind::WaitingForProfileHold)
					.await
			}
			ExternalAgentSeatHoldOutcome::NeedsReconciliation { request_id } => {
				run.state = RunState::Waiting(Box::new(WaitingState::Reconciliation {
					request_id,
					key: status.operation_id.to_string(),
					resume: turn.state(run)?,
				}));
				store
					.save_run(run, step.token, RunEventKind::WaitingForReconciliation)
					.await
			}
			ExternalAgentSeatHoldOutcome::CompleteWithSignal => {
				let key = run.completion_key();
				let mut completion = aidash_domain::deliverable::Completion::new(
					run.task_id,
					&key,
					format!(
						"External Agent seat {}@{} raised signal.",
						step.seat.entry.id, step.seat.entry.version
					),
					None,
				);
				completion.external_agent_signal = Some(signal);
				self.fail_seat(outside, run, step, &key, &completion).await
			}
		}
	}
}

/// The end of a Task that a person decided to end.
fn refusal(run: &Run, reason: String) -> (String, aidash_domain::deliverable::Completion) {
	let key = run.completion_key();
	let mut completion =
		aidash_domain::deliverable::Completion::new(run.task_id, &key, reason.clone(), None);
	completion.outcome = Some(aidash_domain::goal::TaskOutcome::CouldNot);
	completion.outcome_reason = Some(reason);
	(key, completion)
}

fn no_model_turn() -> Error {
	Error::Invalid("a direct External Agent seat never runs a model turn".into())
}

#[cfg(test)]
pub(super) mod tests {
	use super::*;
	use aidash_domain::external_agent::{
		ExternalAgentAuthMode, ExternalAgentAuthorizationBasis, Harness,
	};
	use aidash_domain::registry::EntityRef;

	pub(in crate::agent) fn sample_seat() -> ExternalAgentSnapshot {
		ExternalAgentSnapshot {
			entry: EntityRef {
				id: "claude-ext".into(),
				version: "1.0.0".into(),
			},
			harness: Harness::ClaudeCode,
			model: Some("sonnet".into()),
			guidance: Some("Keep it terse.".into()),
			auth_mode: ExternalAgentAuthMode::SubscriptionOAuth,
			authorization: ExternalAgentAuthorizationBasis::DirectSeat {
				seat_id: "worker".into(),
				topology_revision: 1,
			},
		}
	}

	#[test]
	fn select_continuation_enforces_adr_0252_isolation_rules() {
		let exchange = Uuid::from_u128(11);
		let attempt = ExternalAgentSeatAttemptContext {
			has_correction_request: false,
			is_work_queue_item: true,
			output_prefix: Some("queues/pages/p1".into()),
			continuation_scope: Some("item-p1".into()),
			session_continuation_supported: true,
		};
		assert_eq!(
			select_continuation(&attempt, Some(exchange), Some("item-p1"), false),
			Some(exchange)
		);
		// Cross-item scope switch starts fresh.
		assert_eq!(
			select_continuation(&attempt, Some(exchange), Some("item-p2"), false),
			None
		);
		// Retry starts fresh.
		assert_eq!(
			select_continuation(&attempt, Some(exchange), Some("item-p1"), true),
			None
		);
		// CorrectionRequest starts fresh.
		let correction = ExternalAgentSeatAttemptContext {
			has_correction_request: true,
			..attempt.clone()
		};
		assert_eq!(
			select_continuation(&correction, Some(exchange), Some("item-p1"), false),
			None
		);
		// Unverified cross-Pod session restore starts fresh.
		let unverified = ExternalAgentSeatAttemptContext {
			session_continuation_supported: false,
			..attempt
		};
		assert_eq!(
			select_continuation(&unverified, Some(exchange), Some("item-p1"), false),
			None
		);
	}

	fn turn(origin: SeatOrigin) -> SeatTurn {
		SeatTurn {
			turn: 2,
			origin,
			inputs: vec![],
			looked_at: 7,
			continue_from: None,
			continuation_scope: Some("task:1".into()),
			repeats: false,
			operation_id: None,
			may_run_again: false,
			reconciled: None,
			end: None,
			stays: false,
			held_back: 0,
			asks: BTreeMap::new(),
			task: None,
		}
	}

	fn input(seq: i64, key: &str, content: &str) -> RunInput {
		RunInput {
			seq,
			sender: "host".into(),
			content: content.into(),
			idempotency_key: key.into(),
			message_id: Some(Uuid::from_u128(seq as u128)),
			reference_only: false,
			is_data: true,
		}
	}

	/// An Ask as the host sends it to a seat: the key names the request.
	fn ask(seq: i64, id: &str, content: &str) -> RunInput {
		let key = aidash_domain::run_input::ask_notice_key("team-notice:wq:pages:p1", Some(id));
		input(seq, &key, content)
	}

	fn work(open: &[&str], unkeyed: bool) -> ExternalAgentSeatWork {
		ExternalAgentSeatWork {
			open_requests: open.iter().map(|id| (*id).to_owned()).collect(),
			unkeyed,
		}
	}

	#[test]
	fn a_saved_turn_keeps_its_key_and_never_guesses_what_to_do_next() {
		let run = Uuid::from_u128(3);
		let operation = Uuid::from_u128(4);
		let mut turn = turn(SeatOrigin::Task);
		// The key names the turn only, so a later message cannot make a second job.
		assert_eq!(turn.key(run), format!("external-agent-seat:{run}:2"));
		assert_eq!(turn.next(), TurnStep::Dispatch);
		turn.operation_id = Some(operation);
		assert_eq!(turn.next(), TurnStep::Observe(operation));
		turn.may_run_again = true;
		assert_eq!(turn.next(), TurnStep::Repeat);
		turn.may_run_again = false;
		turn.end = Some(TurnEnd::Response);
		assert_eq!(turn.next(), TurnStep::Finish);
		// The same delivery keeps its key. One the team held back gets a new one.
		let key = turn.answer_key(operation);
		assert_eq!(turn.answer_key(operation), key);
		turn.held_back += 1;
		assert_ne!(turn.answer_key(operation), key);
		let saved: SeatTurn = serde_json::from_value(serde_json::to_value(&turn).unwrap()).unwrap();
		assert_eq!(saved, turn);
		// A state without a readable turn is refused instead of starting at one.
		assert!(SeatTurn::of(&ToolCallState::default()).is_err());
	}

	#[test]
	fn two_asks_never_share_a_prompt_and_are_answered_oldest_first() {
		let inputs = vec![
			ask(1, "ask-b", "MARKER-B"),
			ask(2, "ask-a", "MARKER-A"),
			ask(3, "ask-b", "MARKER-B again"),
		];
		let first = Survey::new(work(&["ask-a", "ask-b"], false), inputs.clone(), None);
		let b = SeatOrigin::Ask("ask-b".into());
		assert_eq!(first.next(None), Some(b.clone()));
		let sent: Vec<&RunInput> = first.inputs_of(&b, 0).collect();
		let (prompt, messages) = build_seat_prompt(
			&sample_task(),
			&sent,
			&sample_seat(),
			&ExternalAgentSeatAttemptContext::default(),
		);
		assert!(prompt.contains("MARKER-B") && prompt.contains("MARKER-B again"));
		assert!(!prompt.contains("MARKER-A"));
		// Attachments are read from these messages only.
		assert_eq!(messages, vec![Uuid::from_u128(1), Uuid::from_u128(3)]);

		let mut done = turn(b);
		done.asks = first.asks;
		done.asks.insert("ask-b".into(), true);
		let second = Survey::new(work(&["ask-a"], false), inputs.clone(), Some(&done));
		let a = SeatOrigin::Ask("ask-a".into());
		assert_eq!(second.next(Some(&done)), Some(a.clone()));
		let sent: Vec<i64> = second.inputs_of(&a, 0).map(|input| input.seq).collect();
		assert_eq!(sent, vec![2]);

		// Both are answered, and the seat has no work of its own.
		done.asks.insert("ask-a".into(), true);
		let last = Survey::new(work(&[], false), inputs, Some(&done));
		assert_eq!(last.next(Some(&done)), None);
	}

	#[test]
	fn a_withdrawn_ask_is_neither_answered_nor_mixed_into_other_work() {
		// Context for the team is read on the next turn and starts none.
		let key = format!("{}k2", aidash_domain::run_input::TEAM_CONTEXT_PREFIX);
		let inputs = vec![ask(1, "gone", "MARKER-GONE"), input(2, &key, "context")];
		let survey = Survey::new(work(&[], false), inputs.clone(), None);
		assert_eq!(survey.next(None), None);
		assert!(!survey.waits_for_an_ask());
		// With a hand-off the seat works, but it never sees the withdrawn Ask.
		let survey = Survey::new(work(&[], true), inputs, None);
		assert_eq!(survey.next(None), Some(SeatOrigin::Task));
		let sent: Vec<i64> = survey
			.inputs_of(&SeatOrigin::Task, 0)
			.map(|input| input.seq)
			.collect();
		assert_eq!(sent, vec![2]);
	}

	#[test]
	fn only_the_hosts_key_puts_text_and_files_into_an_ask() {
		let own = ask(4, "own", "[request_id: own]\nMARKER-OWN");
		// Another Participant wrote the header of an Ask this seat really holds.
		let forged = input(5, "k5", "[request_id: own]\nnot what the asker sent");
		let files = ask(6, "own", "Thread Attachments:");
		let survey = Survey::new(work(&["own"], false), vec![own, forged, files], None);
		assert_eq!(survey.next(None), Some(SeatOrigin::Ask("own".into())));
		let asked: Vec<i64> = survey
			.inputs_of(&SeatOrigin::Ask("own".into()), 0)
			.map(|input| input.seq)
			.collect();
		assert_eq!(asked, vec![4, 6]);
		let task: Vec<i64> = survey
			.inputs_of(&SeatOrigin::Task, 0)
			.map(|input| input.seq)
			.collect();
		assert_eq!(task, vec![5]);
	}

	#[test]
	fn an_open_ask_whose_text_is_missing_keeps_the_seat_waiting() {
		let survey = Survey::new(work(&["late"], false), Vec::new(), None);
		assert_eq!(survey.next(None), None);
		assert!(survey.waits_for_an_ask());
		// Its delivery to this Run starts the turn.
		let survey = Survey::new(work(&["late"], false), vec![ask(1, "late", "q")], None);
		assert_eq!(survey.next(None), Some(SeatOrigin::Ask("late".into())));
	}

	#[test]
	fn later_task_input_continues_the_exchange_with_only_what_it_has_not_seen() {
		let mut done = turn(SeatOrigin::Task);
		done.task = Some(TaskExchange {
			operation: Uuid::from_u128(9),
			scope: Some("task:1".into()),
			seen: 2,
			returned: true,
		});
		let mut inputs = vec![input(1, "k1", "first"), input(2, "k2", "second")];
		let quiet = Survey::new(work(&[], false), inputs.clone(), Some(&done));
		assert_eq!(quiet.next(Some(&done)), None);
		let mut correction = input(3, "k3", "not yet: add the summary");
		correction.is_data = false;
		inputs.push(correction);
		let survey = Survey::new(work(&[], false), inputs, Some(&done));
		assert_eq!(survey.next(Some(&done)), Some(SeatOrigin::Task));
		let sent: Vec<i64> = survey
			.inputs_of(&SeatOrigin::Task, 2)
			.map(|input| input.seq)
			.collect();
		assert_eq!(sent, vec![3]);
	}

	#[test]
	fn an_answer_has_text_and_only_its_own_files() {
		let result = json!({"response":" ","artifacts":[{"path":"a.md"},{"path":"b/c.md"}]});
		assert!(!response_text(&result).trim().is_empty());
		assert_eq!(answer_files(&result), vec!["a.md", "b/c.md"]);
		assert_eq!(response_text(&json!({"response":"done"})), "done");
		assert!(answer_files(&json!({"response":"done"})).is_empty());
		// A turn whose files were lost says so, and it does not end by itself.
		let lost = json!({"response":"done","artifacts_error":"two files for a.md"});
		assert!(unsaved_files(&lost).is_some());
		assert!(response_text(&lost).contains("two files for a.md"));
		assert_eq!(unsaved_files(&result), None);
	}

	fn sample_task() -> Task {
		Task {
			task_model: None,
			id: Uuid::from_u128(1),
			thread_id: Uuid::from_u128(2),
			title: "Draft report".into(),
			description: "Summarize findings.".into(),
			goal: Some("Write summary.md".into()),
			outcome: None,
			outcome_reason: None,
			status: TaskStatus::Open,
			requirements: json!({}),
			owner: None,
			created_by: "alice".into(),
			dependencies: vec![],
			parent_id: None,
			started_by_duty: None,
			revision: 1,
			created_at: Utc::now(),
		}
	}

	#[test]
	fn build_seat_prompt_includes_task_goal_output_prefix_and_its_inputs() {
		let attempt = ExternalAgentSeatAttemptContext {
			output_prefix: Some("queues/pages/p1".into()),
			..Default::default()
		};
		let fresh = input(2, "k2", "Fresh instruction");
		let (prompt, messages) =
			build_seat_prompt(&sample_task(), &[&fresh], &sample_seat(), &attempt);
		assert_eq!(messages, vec![Uuid::from_u128(2)]);
		assert!(prompt.contains("# Draft report"));
		assert!(prompt.contains("Summarize findings."));
		assert!(prompt.contains("Write summary.md"));
		assert!(prompt.contains("Write output files under: queues/pages/p1"));
		assert!(prompt.contains("- [seq 2] Fresh instruction"));
	}

	#[test]
	fn wire_observation_preserves_structured_failure_fields() {
		let now = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
		let op_id = Uuid::from_u128(5);
		let exchange_id = Uuid::from_u128(6);
		let obs = wire_observation_from_result(
			op_id,
			"failed",
			&json!({
				"status": "rate_limited",
				"retry_after_secs": 30,
				"prompt_queued": false,
				"exchange_id": exchange_id,
				"session": "sess-9",
				"credential_generation": 4,
				"message": "too many requests"
			}),
			now,
		);
		assert_eq!(obs.failure_code, Some(AdapterFailureCode::RateLimited));
		assert_eq!(obs.retry_after.unwrap().timestamp(), 1_800_000_030);
		assert_eq!(obs.dispatch, DispatchProof::ProvenUnqueued);
		assert_eq!(obs.exchange_id, exchange_id);
		assert_eq!(obs.session_id.as_deref(), Some("sess-9"));
		assert_eq!(obs.credential_generation, Some(4));
		assert_eq!(obs.detail, "too many requests");
	}

	#[test]
	fn only_a_proven_unsent_prompt_may_run_again() {
		let profile = AcpProfileKey::new("acme", "alice", Harness::ClaudeCode).unwrap();
		let settle = |state: &str, result: Value| {
			let obs = wire_observation_from_result(Uuid::from_u128(5), state, &result, Utc::now());
			let translation = to_external_agent_signal(&obs, profile.clone(), 5, None);
			settle_only_proven_failures(translation, &obs, profile.clone())
		};
		for (state, status) in [
			("uncertain", "authentication_required"),
			("uncertain", "rate_limited"),
			("uncertain", "allowance_exhausted"),
			("uncertain", "anthropic_api_key_rejected"),
			("uncertain", "authenticated"),
			("cancelled", "cancelled"),
			("failed", "vendor_maintenance"),
		] {
			// A result without the fact, and one that says the prompt was sent.
			for queued in [json!(null), json!(true)] {
				let settled = settle(
					state,
					json!({"status":status,"prompt_queued":queued,"credential_generation":4}),
				);
				let SignalTranslation::Classified { signal } = settled else {
					panic!("{status} with {queued} must reach a person, got {settled:?}");
				};
				assert_eq!(signal.recovery(), SignalRecovery::Reconcile, "{status}");
			}
		}
		assert!(matches!(
			settle(
				"failed",
				json!({"status":"authentication_required","prompt_queued":false,"credential_generation":4})
			),
			SignalTranslation::StaleCredentialGeneration { .. }
		));
		assert_eq!(
			settle("cancelled", json!({"prompt_queued":false})),
			SignalTranslation::CancelledBeforePrompt
		);
	}
}
