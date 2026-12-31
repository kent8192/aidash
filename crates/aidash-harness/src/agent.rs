//! The part of task_runs.context_state owned by the harness. A model reply is
//! recorded before carrying out any of its calls, and each call advances a
//! durable cursor before the next one can start.
use crate::{
	Binding, Invocation, ToolOutcome, activity, brief,
	coordination::{self, Effect},
	dispatch,
	recovery::Archive,
};
use aidash_application::{Error, Result, coordination::WorkspaceState};
use aidash_domain::{
	AgentEngine, NoticePriority, RunAuthority, RunKind, TaskRun,
	agent_result::AgentResult,
	budgets::NewReservation,
	identity::Principal,
	ids::{AttemptId, ExecutionGeneration},
	memory::{SourceItem, extraction::Extraction, lookup::Lookup},
	projection::{
		CacheScope,
		native::{Envelope, NativeContext, NativeMessage, Source},
	},
	provider::{ModelContext, ModelRequest, ModelResponse, NUL_ARGUMENTS_MARKER, ToolCall},
	run_activity::RunActivityKind,
	task::Leave,
	tool::{AdmissionRefusal, ArgumentRefusal, BuiltinTool},
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeSet, VecDeque};
use uuid::Uuid;

mod compaction;
pub(crate) use compaction::RETRIES;

/// Where a Run's context keeps the conversation of Aidash's own loop.
const CONTEXT: &str = aidash_application::coordination::CONVERSATION;

/// The call that went to the Runtime, and when.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
enum OpenInvocation {
	/// Opened in this generation, by a Worker that notes a command before it sends it to a Pod.
	Tracked(Uuid, DateTime<Utc>, ExecutionGeneration),
	/// Opened by a Worker of an earlier version, which made no such note. It stays like this when
	/// another Worker takes the call over, because the command may have been sent all the same.
	Legacy(Uuid, DateTime<Utc>),
}

impl OpenInvocation {
	fn id(self) -> Uuid {
		match self {
			Self::Tracked(id, ..) | Self::Legacy(id, _) => id,
		}
	}

	fn opened_at(self) -> DateTime<Utc> {
		match self {
			Self::Tracked(_, at, _) | Self::Legacy(_, at) => at,
		}
	}

	fn started_in(self) -> Option<ExecutionGeneration> {
		match self {
			Self::Tracked(.., generation) => Some(generation),
			Self::Legacy(..) => None,
		}
	}
}

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Progress {
	pub steps: u64,
	history: Vec<NativeMessage>,
	bound: BTreeSet<String>,
	calls: VecDeque<ToolCall>,
	invocation: Option<OpenInvocation>,
	inference: Option<AttemptId>,
	answer: Option<String>,
	supplied: Vec<SourceItem>,
	gap: Option<Value>,
	question: Option<Envelope>,
	responses: Vec<NativeMessage>,
	// Only a new explicit call can populate this. The lookup itself happens
	// with the next reservation so no result or index is stored for replay.
	lookups: Vec<(usize, Lookup)>,
	/// The version of the Cache Salt Key that the first call of the Run had.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	cache_key: Option<u32>,
	/// What the provider counted in the last prompt. `None` after older turns were folded.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	prompt_tokens: Option<u64>,
	/// Stands for the turns that are no longer in the history.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	summary: Option<compaction::Summary>,
}

/// What a call gave back.
struct Returned {
	result: Value,
	source_bytes: Option<u64>,
	notes: Option<(usize, bool)>,
}

impl Returned {
	fn plain(result: AgentResult) -> Result<Self> {
		Ok(Self {
			result: serde_json::to_value(result)?,
			source_bytes: None,
			notes: None,
		})
	}
}

pub(crate) enum Action {
	Infer(Box<TaskRun>),
	Invoke {
		invocation: Box<Invocation>,
		recovering: bool,
		/// The step that the answer completes.
		step: u64,
	},
	/// The next call can let go of the Run at once. Nothing has changed yet: save the Scratch Space
	/// through this step first, so that it commits with the call.
	Save(u64),
	/// The last step that the Run has completed.
	Progress(u64),
	Released,
}

/// What came of an [`Action::Save`].
#[derive(Clone)]
pub(crate) enum Saving {
	/// It was not asked for yet.
	Unasked,
	Failed,
	/// The copy, and the step that it was saved for.
	Saved(Archive, u64),
}

/// Whether the Run may be let go of, or have to wait for its model, in the transaction or the Slot
/// step that carries out `tool`. Retiring is left out, because an ended Run needs no files.
fn can_let_go(tool: BuiltinTool) -> bool {
	matches!(
		tool,
		BuiltinTool::HumanRequest
			| BuiltinTool::TaskWait
			| BuiltinTool::PeerWait
			| BuiltinTool::CandidateSubmit
			| BuiltinTool::MemoryLookup
	)
}

impl Progress {
	pub fn load(state: &WorkspaceState, auth: RunAuthority) -> Result<Self> {
		let saved = state.task(auth.task_id)?.kept(auth.run_id, CONTEXT)?;
		Ok(saved.unwrap_or_default())
	}

	pub fn save(&self, state: &mut WorkspaceState, auth: RunAuthority) -> Result<()> {
		state
			.task_mut(auth.task_id)?
			.keep(auth.run_id, CONTEXT, self)
	}

	pub fn scratch_gap(&mut self, restored: u64) {
		self.gap = Some(json!({
			"scratch_gap_detected":true, "restored_through_step":restored, "last_step":self.steps,
			"message":"Scratch files changed after this checkpoint may be missing. Recheck them before use."
		}));
	}

	fn notice(&mut self, source: Source, content: Value) {
		self.history.push(brief::data(source, content));
	}

	/// Count a finished step. The Run may have been let go of by it.
	fn count(&mut self, state: &mut WorkspaceState, auth: RunAuthority) -> Result<()> {
		self.steps = self.next_step()?;
		self.save(state, auth)
	}

	fn next_step(&self) -> Result<u64> {
		self.steps
			.checked_add(1)
			.ok_or_else(|| Error::Conflict("step counter exhausted".into()))
	}

	fn advanced(
		&mut self,
		state: &mut WorkspaceState,
		auth: RunAuthority,
		now: DateTime<Utc>,
	) -> Result<()> {
		coordination::progressed(state, auth, now)?;
		self.count(state, auth)
	}

	/// Starting a fresh lease does not replay an earlier Memory Lookup.
	///
	/// A model call whose answer never arrived is not waited for: no provider reports it later, and
	/// a completion changes nothing outside, so the next step simply asks again. Its reservation
	/// stays outstanding until a receipt settles it.
	pub fn recover(
		state: &mut WorkspaceState,
		auth: RunAuthority,
		now: DateTime<Utc>,
	) -> Result<Option<u64>> {
		let mut progress = Self::load(state, auth)?;
		progress.lookups.clear();
		if let Some(attempt) = progress.inference {
			state
				.reservations
				.get(&attempt)
				.filter(|r| {
					r.workspace_id == auth.workspace_id
						&& r.task_id == auth.task_id
						&& r.run_id == auth.run_id
				})
				.ok_or_else(|| Error::Conflict("missing inference reservation".into()))?;
			// This leaves one that is settled already as it is.
			state.mark_unknown(attempt, now)?;
			progress.inference = None;
			progress.notice(
				Source::Step,
				json!({"inference_settled_without_response":attempt}),
			);
		}
		if let Some(input) = state
			.task_mut(auth.task_id)?
			.wait_inputs
			.remove(&auth.run_id)
		{
			// A response to the first call in a batch must outlive a second
			// wait, but cannot split an Assistant message from its receipts.
			progress
				.responses
				.push(brief::resolved(progress.question.take(), input));
		}
		progress.save(state, auth)?;
		Ok(Some(progress.steps))
	}

	pub fn needs_workspace(state: &WorkspaceState, auth: RunAuthority) -> Result<bool> {
		let progress = Self::load(state, auth)?;
		Ok((progress.answer.is_some()
			&& state.task(auth.task_id)?.run(auth.run_id)?.role_kind == RunKind::Dreaming)
			|| progress
				.calls
				.front()
				.is_some_and(|call| coordination::workspace_tool(&call.name)))
	}

	pub fn has_lookups(state: &WorkspaceState, auth: RunAuthority) -> Result<bool> {
		Ok(!Self::load(state, auth)?.lookups.is_empty())
	}

	/// A copy that was saved for the next call commits only if that call is carried out. An Urgent
	/// Notice can discard the call instead, and then the Run never takes the step of the copy.
	pub fn next(
		state: &mut WorkspaceState,
		auth: RunAuthority,
		free_slots: u64,
		saving: &Saving,
		now: DateTime<Utc>,
	) -> Result<Action> {
		let run = state.admit(auth, now)?.clone();
		let mut progress = Self::load(state, auth)?;
		if let Some(answer) = progress.answer.take() {
			match run.role_kind {
				RunKind::GoalJudge => {
					if !coordination::judge(state, auth, &answer, now)? {
						progress.notice(Source::Step, json!({"error":coordination::NO_VERDICT}));
						progress.advanced(state, auth, now)?;
						return Ok(Action::Progress(progress.steps));
					}
				}
				RunKind::Participant => {
					if state.has_retirement_blocking_news(auth, now)? {
						progress.save(state, auth)?;
						return Ok(Action::Infer(Box::new(run)));
					}
					coordination::depart(state, auth, &answer, now)?;
				}
				RunKind::Dreaming => match serde_json::from_str::<Extraction>(&answer) {
					Ok(extraction) => {
						let leave = match state.save_extraction(
							auth,
							&progress.supplied,
							extraction,
							now,
						) {
							Ok(_) => Leave::Done,
							Err(Error::Conflict(_)) => Leave::Failed,
							Err(error) => return Err(error),
						};
						state.leave(auth, leave, now)?;
					}
					Err(_) => state.leave(auth, Leave::Failed, now)?,
				},
			}
			return Ok(Action::Released);
		}
		let Some(call) = progress.calls.front().cloned() else {
			return Ok(Action::Infer(Box::new(run)));
		};
		if run.role_kind == RunKind::Participant && progress.invocation.is_none() {
			if let Some(urgent) = state.next_urgent(auth, now)?
				&& activity::interrupt(state, auth, urgent, now)?
			{
				progress.discard_unstarted()?;
				progress.save(state, auth)?;
				return Ok(Action::Infer(Box::new(run)));
			}
			if state
				.task(auth.task_id)?
				.pending_notices(auth.run_id)?
				.iter()
				.any(|n| n.priority >= NoticePriority::High)
				&& let Some(news) = state.turn(auth, now)?
			{
				activity::notices(state, auth, &news.notices, now)?;
				progress
					.responses
					.push(brief::data(Source::TurnNotice, serde_json::to_value(news)?));
			}
		}
		let refusal = if !brief::available(&call.name, run.role_kind) {
			AgentResult::rejected(&AdmissionRefusal::RunKind)
		} else if !progress.bound.contains(&call.name) {
			AgentResult::rejected(&AdmissionRefusal::NotBound)
		} else if !call.arguments.is_object()
			|| call.arguments.get(NUL_ARGUMENTS_MARKER).is_some()
			|| call.unparsed_arguments().is_some()
		{
			AgentResult::rejected(&ArgumentRefusal::NotDecoded {
				words: "Arguments must be a JSON object without NUL.".into(),
			})
		} else if progress.invocation.is_some()
			&& let Some(unknown) = coordination::left_open(&call.name)
		{
			unknown
		} else {
			let effect = match BuiltinTool::parse(&call.name) {
				Some(tool) if matches!(saving, Saving::Unasked) && can_let_go(tool) => {
					// The Notices taken in above count as told once this commits.
					progress.save(state, auth)?;
					return Ok(Action::Save(progress.next_step()?));
				}
				Some(tool) => {
					// From here on the transaction completes the step or changes nothing. The call
					// can end the lease, which a commit needs.
					if let Saving::Saved(copy, step) = saving
						&& *step == progress.next_step()?
					{
						state.commit_scratch(auth, copy.id, *step, &copy.sha256, now)?;
					}
					coordination::carry_out(state, auth, tool, &call.arguments, free_slots, now)?
				}
				None => None,
			};
			return match effect {
				Some(effect) => progress.took_effect(state, run, effect, now),
				None => progress.invoke(state, run, call, now),
			};
		};
		progress.answered(state, auth, Returned::plain(refusal)?, now)?;
		progress.advanced(state, auth, now)?;
		Ok(Action::Progress(progress.steps))
	}

	fn discard_unstarted(&mut self) -> Result<()> {
		let index = self
			.history
			.iter()
			.rposition(|part| matches!(part, NativeMessage::Assistant { .. }))
			.ok_or_else(|| Error::Conflict("missing assistant tool batch".into()))?;
		let confirmed = self.history.len() - index - 1;
		if confirmed == 0 {
			self.history.pop();
		} else if let NativeMessage::Assistant { tool_calls, .. } = &mut self.history[index] {
			tool_calls.truncate(confirmed);
		}
		self.calls.clear();
		Ok(())
	}

	fn invoke(
		mut self,
		state: &mut WorkspaceState,
		run: TaskRun,
		call: ToolCall,
		now: DateTime<Utc>,
	) -> Result<Action> {
		let auth = run.authority();
		let recovering = self.invocation.is_some();
		let open = *self
			.invocation
			.get_or_insert_with(|| OpenInvocation::Tracked(Uuid::new_v4(), now, auth.generation));
		self.save(state, auth)?;
		let step = self.next_step()?;
		let investigating = (run.role_kind == RunKind::GoalJudge)
			.then(|| brief::candidate(state, auth))
			.transpose()?;
		Ok(Action::Invoke {
			invocation: Box::new(Invocation {
				id: open.id(),
				authority: auth,
				call,
				investigating,
				started_in: open.started_in(),
			}),
			recovering,
			step,
		})
	}

	fn took_effect(
		mut self,
		state: &mut WorkspaceState,
		run: TaskRun,
		effect: Effect,
		now: DateTime<Utc>,
	) -> Result<Action> {
		let auth = run.authority();
		let mut notes = None;
		let (result, parting) = match effect {
			Effect::Done(data) => (AgentResult::Done { data }, None),
			Effect::Lookup(query) => {
				// The Agent gets the notes with its next model call. Here they are only counted.
				let found = state.memory_lookup(Principal::Run(auth), &query, now)?;
				notes = Some((found.notes.len(), found.has_more));
				self.lookups.push((self.history.len(), query));
				let data = json!({"message":"Memory is not replayed. Call memory_lookup again for current suggestions."});
				(AgentResult::Done { data }, None)
			}
			Effect::Parting(parting) => {
				self.question = parting.question();
				(parting.answer(), Some(parting))
			}
		};
		let returned = Returned {
			notes,
			..Returned::plain(result)?
		};
		self.answered(state, auth, returned, now)?;
		self.count(state, auth)?;
		if let Some(parting) = parting {
			parting.leave(state, auth, now)?;
		}
		if state.admit(auth, now).is_err() {
			return Ok(Action::Released);
		}
		// Finish an explicit lookup in this Slot even at the end of its
		// quantum. A recovery must never turn a stale lookup into a read.
		if self.calls.is_empty() && !self.lookups.is_empty() {
			return Ok(Action::Infer(Box::new(run)));
		}
		Ok(Action::Progress(self.steps))
	}

	/// Take in what the oldest open call returned.
	fn answered(
		&mut self,
		state: &mut WorkspaceState,
		auth: RunAuthority,
		returned: Returned,
		now: DateTime<Utc>,
	) -> Result<()> {
		let Returned {
			result,
			source_bytes,
			notes,
		} = returned;
		let call = self
			.calls
			.pop_front()
			.ok_or_else(|| Error::Conflict("no pending tool call".into()))?;
		let started_at = self
			.invocation
			.take()
			.map_or(now, OpenInvocation::opened_at);
		let kind = if source_bytes.is_some() {
			RunActivityKind::SourceRead
		} else if activity::concerns_the_others(&call.name) {
			RunActivityKind::CoordinationCall
		} else {
			RunActivityKind::ToolCall
		};
		activity::tool_call(
			state,
			auth,
			activity::Answered {
				kind,
				call_id: &call.id,
				name: &call.name,
				arguments: &call.arguments,
				result: &result,
				source_bytes,
				notes,
				started_at,
			},
			now,
		)?;
		self.history.push(NativeMessage::Tool {
			tool_call_id: call.id,
			envelope: brief::envelope(Source::Tool, json!({"tool":call.name}), result),
			media: Vec::new(),
		});
		Ok(())
	}

	pub fn tool(
		state: &mut WorkspaceState,
		auth: RunAuthority,
		id: Uuid,
		outcome: ToolOutcome,
		now: DateTime<Utc>,
	) -> Result<Action> {
		state.admit(auth, now)?;
		let mut progress = Self::load(state, auth)?;
		if progress.invocation.is_none_or(|open| open.id() != id) {
			return Err(Error::Conflict("tool result is stale".into()));
		}
		let (result, source_bytes, parting) = outcome.into_parts();
		let returned = Returned {
			source_bytes,
			..Returned::plain(result)?
		};
		progress.answered(state, auth, returned, now)?;
		progress.advanced(state, auth, now)?;
		match parting {
			Some(parting) => {
				parting.leave(state, auth, now)?;
				Ok(Action::Released)
			}
			None => Ok(Action::Progress(progress.steps)),
		}
	}

	/// The rejected transaction has rolled back. No tool was dispatched.
	pub fn reject(
		state: &mut WorkspaceState,
		auth: RunAuthority,
		refusal: Value,
		now: DateTime<Utc>,
	) -> Result<Action> {
		state.admit(auth, now)?;
		let mut progress = Self::load(state, auth)?;
		if progress.invocation.is_some() {
			return Err(Error::Conflict("already started tool".into()));
		}
		let waiting = progress
			.calls
			.front()
			.is_some_and(|call| call.name == BuiltinTool::PeerWait.name());
		if progress.answer.take().is_some() {
			progress.notice(Source::Step, json!({"answer_refused":refusal}));
		} else {
			let returned = Returned {
				result: refusal,
				source_bytes: None,
				notes: None,
			};
			progress.answered(state, auth, returned, now)?;
		}
		if waiting {
			progress.count(state, auth)?;
		} else {
			progress.advanced(state, auth, now)?;
		}
		Ok(Action::Progress(progress.steps))
	}

	pub fn prepare(
		state: &mut WorkspaceState,
		auth: RunAuthority,
		binding: &Binding,
		attempt: AttemptId,
		now: DateTime<Utc>,
	) -> Result<ModelRequest> {
		let run = state.admit(auth, now)?;
		let role = run.role_kind;
		let window = match state.engine(run)? {
			AgentEngine::InternalModel { model_id } => state
				.registry
				.models
				.get(&model_id)
				.map(|model| model.definition.context_window),
			AgentEngine::ExternalAcp { .. } => None,
		};
		let mut progress = Self::load(state, auth)?;
		if progress.inference.is_some() || !progress.calls.is_empty() || progress.answer.is_some() {
			return Err(Error::Conflict("previous step has not settled".into()));
		}
		if let Some(gap) = progress.gap.take() {
			progress.notice(Source::PodNotice, gap);
		}
		progress.history.append(&mut progress.responses);
		if role != RunKind::Dreaming {
			state.begin_notice_turn(auth, window, now)?;
			if let Some(news) = state.turn(auth, now)? {
				activity::notices(state, auth, &news.notices, now)?;
				progress.notice(Source::TurnNotice, serde_json::to_value(news)?);
			}
		}
		progress.compact(binding.context_window);
		let input = if role == RunKind::Dreaming {
			let inputs = state.dreaming_inputs(auth, now)?;
			progress.supplied = inputs.iter().map(|(source, _)| *source).collect();
			json!({"items":inputs})
		} else {
			brief::input(state, auth, role)?
		};
		let mut history = progress.history.clone();
		for (index, query) in progress.lookups.iter() {
			let Some(NativeMessage::Tool { envelope, .. }) = history.get_mut(*index) else {
				return Err(Error::Conflict("missing memory tool result".into()));
			};
			let found = state.memory_lookup(Principal::Run(auth), query, now)?;
			envelope.content = serde_json::to_value(AgentResult::Done {
				data: serde_json::to_value(found)?,
			})?;
		}
		aidash_domain::projection::native::check_model_turns(&history)?;
		let tools: Vec<_> = binding
			.tools
			.iter()
			.filter(|t| brief::available(&t.name, role))
			.cloned()
			.collect();
		progress.bound = tools.iter().map(|t| t.name.clone()).collect();
		let cache_scope = binding.cache_keys.as_ref().map(|keys| {
			let key_version = keys.version(progress.cache_key);
			progress.cache_key = Some(key_version);
			CacheScope {
				workspace_id: auth.workspace_id,
				key_version,
			}
		});
		let task = brief::envelope(Source::Task, json!({"task_id":auth.task_id}), input);
		let summary = progress.summary.as_ref().map(compaction::Summary::envelope);
		let request = ModelRequest {
			instructions: format!(
				"{}\n{}\n{}",
				binding.instructions,
				brief::role(role),
				brief::DATA_RULE
			),
			context: ModelContext::Native(NativeContext {
				revision: Default::default(),
				run_message_summary: None,
				standalone: false,
				attachments: std::iter::once(task).chain(summary).collect(),
				history,
				volatile: "{}".into(),
				harness: None,
			}),
			tools,
			input_format: binding.input_format,
			max_output_tokens: binding.max_output_tokens,
			response_format: (role == RunKind::Dreaming).then(Extraction::response_format),
			routing_run: Some(auth.run_id.get()),
			cache_scope,
			cache_breakpoints: binding.cache_breakpoints,
			..Default::default()
		};
		let reservation = NewReservation {
			attempt_id: attempt,
			tenant_id: state.tenant.id,
			authority: auth,
			purpose: role.into(),
			request_digest: request.inference_digest(),
			payment: binding.route.payment(),
		};
		dispatch::begin(state, reservation, binding.route.clone(), now)?;
		progress.inference = Some(attempt);
		progress.save(state, auth)?;
		Ok(request)
	}

	pub fn retry(state: &mut WorkspaceState, auth: RunAuthority, attempt: AttemptId) -> Result<()> {
		let mut progress = Self::load(state, auth)?;
		if progress.inference.take() != Some(attempt) {
			return Err(Error::Conflict("retry for another dispatch".into()));
		}
		progress.save(state, auth)
	}

	/// The provider refused the prompt as too large. `false` if it cannot get any smaller, which
	/// leaves the call as it is.
	pub fn retry_smaller(
		state: &mut WorkspaceState,
		auth: RunAuthority,
		attempt: AttemptId,
		tried: usize,
	) -> Result<bool> {
		let mut progress = Self::load(state, auth)?;
		if progress.inference != Some(attempt) {
			return Err(Error::Conflict("retry for another dispatch".into()));
		}
		if !progress.shrink(tried) {
			return Ok(false);
		}
		progress.inference = None;
		progress.save(state, auth)?;
		Ok(true)
	}

	/// Returns the step that the reply completes.
	pub fn answer(
		state: &mut WorkspaceState,
		auth: RunAuthority,
		attempt: AttemptId,
		mut response: ModelResponse,
		now: DateTime<Utc>,
	) -> Result<u64> {
		let kind = state.admit(auth, now)?.role_kind;
		let mut progress = Self::load(state, auth)?;
		if progress.inference != Some(attempt) {
			return Err(Error::Conflict("model reply is stale".into()));
		}
		if kind == RunKind::Participant {
			state.note_inference_completed(auth, now)?;
		}
		response.sanitize_for_storage();
		progress.lookups.clear();
		progress.inference = None;
		progress.prompt_tokens = response.reported.input_tokens;
		if response.tool_calls.is_empty() || kind == RunKind::Dreaming {
			progress.answer = Some(response.text);
		} else {
			if !response.provider_activity.is_empty() {
				progress.history.push(NativeMessage::ProviderActivity {
					items: response.provider_activity,
				});
			}
			progress.calls = response.tool_calls.clone().into();
			progress.history.push(NativeMessage::Assistant {
				text: (!response.text.is_empty()).then_some(response.text),
				tool_calls: response.tool_calls,
				reasoning: response.reasoning,
			});
		}
		if !progress.calls.is_empty()
			&& progress
				.calls
				.iter()
				.all(|call| call.name == BuiltinTool::PeerWait.name())
		{
			progress.count(state, auth)?;
		} else {
			progress.advanced(state, auth, now)?;
		}
		Ok(progress.steps)
	}
}
