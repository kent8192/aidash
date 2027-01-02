//! The part of task_runs.context_state owned by the harness. A model reply is
//! recorded before carrying out any of its calls, and each call advances a
//! durable cursor before the next one can start.
use crate::{
	Binding, Invocation, ToolOutcome, activity, brief,
	coordination::{self, Effect},
	dispatch,
};
use aidash_application::{Error, Result, coordination::WorkspaceState};
use aidash_domain::{
	AgentEngine, CheckpointRecord, NoticePriority, RecoveryReport, RunAuthority, RunKind, TaskRun,
	agent_result::AgentResult,
	budgets::NewReservation,
	identity::Principal,
	ids::{AttemptId, ExecutionGeneration},
	media::{AnchoredMedia, MediaKey, MediaOmission, MediaReference},
	memory::{SourceItem, extraction::Extraction, lookup::Lookup},
	projection::{
		CacheScope,
		native::{Envelope, NativeContext, NativeMessage, Source},
	},
	provider::{
		ContentPart, ModelContext, ModelRequest, ModelResponse, NUL_ARGUMENTS_MARKER, ToolCall,
	},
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

/// Where it keeps what this version adds to the conversation, see [`More`]. This has no more than a
/// few kilobytes, so it comes with every look at a Workspace.
const MORE: &str = "harness_more";

/// What a Worker of 18d2af1c9ab does not know. During a rolling upgrade such a Worker can take the
/// Run over and give it back. It refuses a conversation with a field that it does not know, and
/// leaves everything beside the conversation as it is. So a new field goes in here, and what that
/// Worker has made untrue is found by `as_of`.
#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct More {
	sample: Vec<(aidash_domain::ids::NoteId, i64)>,
	recalled: Option<aidash_domain::ids::GoalRevision>,
	/// The lease that wrote this, and the steps of the Run then.
	as_of: Option<(ExecutionGeneration, u64)>,
	/// The call that a Worker of this version opened last, and in which generation. It notes a
	/// command before it sends it to a Pod.
	tracked: Option<(Uuid, ExecutionGeneration)>,
	/// The version of the Cache Salt Key that the first call of the Run had.
	cache_key: Option<u32>,
	/// What the provider counted in the last prompt. `None` after older turns were folded.
	prompt_tokens: Option<u64>,
	/// Stands for the turns that are no longer in the history.
	summary: Option<compaction::Summary>,
	/// Anchored media references currently in `Progress.history`, mirrored in `MORE` so
	/// read-only `read_task` queries can resolve media without loading `CONVERSATION` (ADR 0295 AC8).
	media_anchors: Vec<AnchoredMedia>,
}

impl More {
	/// Forget what may be untrue for the holder of `generation`, who finds the Run after `steps`.
	fn check(&mut self, generation: ExecutionGeneration, steps: u64) {
		let Some((last, counted)) = self.as_of else {
			return;
		};
		// Every lease of this version writes this first. If one did not, its Worker may have sent the
		// open command without a note.
		if last != generation && last.next().ok() != Some(generation) {
			self.tracked = None;
		}
		if counted != steps {
			self.prompt_tokens = None;
		}
	}
}

/// Exactly the fields that 18d2af1c9ab has, apart from [`More`].
#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Progress {
	pub steps: u64,
	history: Vec<NativeMessage>,
	bound: BTreeSet<String>,
	calls: VecDeque<ToolCall>,
	/// The call that went to the Runtime, and when.
	invocation: Option<(Uuid, DateTime<Utc>)>,
	inference: Option<AttemptId>,
	answer: Option<String>,
	supplied: Vec<SourceItem>,
	gap: Option<Value>,
	question: Option<Envelope>,
	responses: Vec<NativeMessage>,
	// Only a new explicit call can populate this. The lookup itself happens
	// with the next reservation so no result or index is stored for replay.
	lookups: Vec<(usize, Lookup)>,
	#[serde(skip)]
	more: More,
}

/// What a call gave back.
struct Returned {
	result: Value,
	source_bytes: Option<u64>,
	notes: Option<(usize, bool)>,
	media: Option<MediaReference>,
}

impl Returned {
	fn plain(result: AgentResult) -> Result<Self> {
		Ok(Self {
			result: serde_json::to_value(result)?,
			source_bytes: None,
			notes: None,
			media: None,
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
	Saved(CheckpointRecord, u64),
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
		let task = state.task(auth.task_id)?;
		let mut progress: Self = task.kept(auth.run_id, CONTEXT)?.unwrap_or_default();
		progress.more = task.kept(auth.run_id, MORE)?.unwrap_or_default();
		progress.more.check(auth.generation, progress.steps);
		Ok(progress)
	}

	pub fn save(&mut self, state: &mut WorkspaceState, auth: RunAuthority) -> Result<()> {
		self.more.as_of = Some((auth.generation, self.steps));
		self.more.media_anchors = self
			.history
			.iter()
			.flat_map(NativeMessage::anchored_media)
			.cloned()
			.collect();
		let task = state.task_mut(auth.task_id)?;
		task.keep(auth.run_id, CONTEXT, self)?;
		task.keep(auth.run_id, MORE, &self.more)
	}

	pub fn scratch_recovered(&mut self, report: &RecoveryReport, role: RunKind) {
		if let Some(existing) = &self.gap
			&& !report.fallback_used
			&& !report.pod_replaced
			&& report.failure.is_none()
			&& existing.get("scratch_recovery").is_some()
		{
			// A previous lease recovered and crashed before delivering its notice to the model;
			// keep that notice so its fallback or save-failure advice is not overwritten.
			return;
		}
		let mut told = json!({ "scratch_recovery": report.summary(role) });
		if report.has_gap()
			|| self
				.gap
				.as_ref()
				.is_some_and(|prior| prior["scratch_gap_detected"] == true)
		{
			told["scratch_gap_detected"] = json!(true);
		}
		if report.failure.is_none()
			&& let Some(prior) = self
				.gap
				.as_ref()
				.and_then(|prior| prior["scratch_recovery"].as_str())
			&& prior.contains("Last save failed")
		{
			told["prior_scratch_recovery"] = json!(prior);
		}
		self.gap = Some(told);
	}

	pub fn has_pending_gap(&self) -> bool {
		self.gap
			.as_ref()
			.is_some_and(|gap| gap["scratch_gap_detected"] == true)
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
		let progress = Self::load(state, auth)?;
		Ok(!progress.lookups.is_empty()
			|| progress.more.recalled != Some(state.task(auth.task_id)?.task.current_goal_revision))
	}

	/// A copy that was saved for the next call commits only if that call is carried out. An Urgent
	/// Notice can discard the call instead, and then the Run never takes the step of the copy.
	pub fn next(
		state: &mut WorkspaceState,
		auth: RunAuthority,
		free_slots: u64,
		saving: &Saving,
		checkpoint_quota: u64,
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
					Ok(mut extraction) => {
						let hints = std::mem::take(&mut extraction.hints);
						let conclusions = std::mem::take(&mut extraction.conclusions);
						let leave = match state.save_extraction(
							auth,
							&progress.supplied,
							extraction,
							now,
						) {
							Ok(_) => {
								state.enrich(auth, &progress.more.sample, hints, now)?;
								state.synthesize(auth, &progress.more.sample, conclusions, now)?;
								Leave::Done
							}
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
						state.commit_checkpoint_with_quota(
							auth,
							copy.clone(),
							checkpoint_quota,
							now,
						)?;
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
		let (id, _) = *self.invocation.get_or_insert_with(|| (Uuid::new_v4(), now));
		if !recovering {
			self.more.tracked = Some((id, auth.generation));
		}
		self.save(state, auth)?;
		let step = self.next_step()?;
		let investigating = (run.role_kind == RunKind::GoalJudge)
			.then(|| brief::candidate(state, auth))
			.transpose()?;
		Ok(Action::Invoke {
			invocation: Box::new(Invocation {
				id,
				authority: auth,
				call,
				investigating,
				started_in: self
					.more
					.tracked
					.and_then(|(tracked, generation)| (tracked == id).then_some(generation)),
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
	) -> Result<Option<MediaKey>> {
		let Returned {
			result,
			source_bytes,
			notes,
			media,
		} = returned;
		let call = self
			.calls
			.pop_front()
			.ok_or_else(|| Error::Conflict("no pending tool call".into()))?;
		let started_at = self.invocation.take().map_or(now, |(_, at)| at);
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
		let mut anchored = Vec::new();
		let media_key = if let Some(reference) = media {
			let key = MediaKey {
				seq: self.next_step()?,
				index: 0,
			};
			anchored.push(AnchoredMedia { key, reference });
			Some(key)
		} else {
			None
		};
		self.history.push(NativeMessage::Tool {
			tool_call_id: call.id,
			envelope: brief::envelope(Source::Tool, json!({"tool":call.name}), result),
			media: anchored,
		});
		Ok(media_key)
	}

	pub fn tool(
		state: &mut WorkspaceState,
		auth: RunAuthority,
		id: Uuid,
		outcome: ToolOutcome,
		now: DateTime<Utc>,
	) -> Result<(Action, Option<MediaKey>)> {
		state.admit(auth, now)?;
		let mut progress = Self::load(state, auth)?;
		if progress.invocation.is_none_or(|(open, _)| open != id) {
			return Err(Error::Conflict("tool result is stale".into()));
		}
		let (result, source_bytes, media, parting) = outcome.into_parts();
		let returned = Returned {
			source_bytes,
			media: media.map(|item| item.reference),
			..Returned::plain(result)?
		};
		let media_key = progress.answered(state, auth, returned, now)?;
		progress.advanced(state, auth, now)?;
		match parting {
			Some(parting) => {
				parting.leave(state, auth, now)?;
				Ok((Action::Released, media_key))
			}
			None => Ok((Action::Progress(progress.steps), media_key)),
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
				media: None,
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

	/// Collect every anchored media reference currently present in the Run's conversation history.
	///
	/// Reads only `MORE` (`harness_more`), which stays present when `read_workspace` / `read_task`
	/// omits `CONVERSATION`.
	pub fn pending_media_anchors(
		state: &WorkspaceState,
		auth: RunAuthority,
	) -> Result<Vec<AnchoredMedia>> {
		let task = state.task(auth.task_id)?;
		let more: More = task.kept(auth.run_id, MORE)?.unwrap_or_default();
		Ok(more.media_anchors)
	}

	#[cfg(test)]
	pub fn prepare(
		state: &mut WorkspaceState,
		auth: RunAuthority,
		binding: &Binding,
		attempt: AttemptId,
		now: DateTime<Utc>,
	) -> Result<ModelRequest> {
		Self::prepare_with_media(
			state,
			auth,
			binding,
			attempt,
			&std::collections::BTreeMap::new(),
			now,
		)
	}

	pub fn prepare_with_media(
		state: &mut WorkspaceState,
		auth: RunAuthority,
		binding: &Binding,
		attempt: AttemptId,
		resolved_media: &std::collections::BTreeMap<MediaKey, ContentPart>,
		now: DateTime<Utc>,
	) -> Result<ModelRequest> {
		let run = state.admit(auth, now)?;
		let role = run.role_kind;
		let (window, accepts_images) = match state.engine(run)? {
			AgentEngine::InternalModel { model_id } => match state.registry.models.get(&model_id) {
				Some(model) => (
					Some(model.definition.context_window),
					model.definition.modalities.iter().any(|m| m == "image"),
				),
				None => (None, true),
			},
			AgentEngine::ExternalAcp { .. } => (None, true),
		};
		let mut progress = Self::load(state, auth)?;
		if progress.inference.is_some() || !progress.calls.is_empty() || progress.answer.is_some() {
			return Err(Error::Conflict("previous step has not settled".into()));
		}
		if let Some(gap) = progress.gap.take() {
			progress.notice(Source::PodNotice, gap);
		}
		if let Some(failure) = state.tell_checkpoint_failure(auth, now)? {
			let told = json!({"scratch_save_failed": failure.code(), "message": failure.advice()});
			progress.notice(Source::PodNotice, told);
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
			let sample = state.learning_sample(auth, now)?;
			progress.more.sample = sample.iter().map(|n| (n.id, n.revision)).collect();
			let observations:Vec<_>=sample.iter().map(|n|json!({"title":n.content.title,"excerpt":n.content.body.chars().take(320).collect::<String>(),"tags":n.content.tags})).collect();
			let targets = if sample.is_empty() {
				Vec::new()
			} else {
				review_targets(state)
			};
			json!({"items":inputs,"observations":observations,"targets":targets})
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
			let key_version = keys.version(progress.more.cache_key);
			progress.more.cache_key = Some(key_version);
			CacheScope {
				workspace_id: auth.workspace_id,
				key_version,
			}
		});
		let task = brief::envelope(Source::Task, json!({"task_id":auth.task_id}), input);
		let summary = progress
			.more
			.summary
			.as_ref()
			.map(compaction::Summary::envelope);
		let mut volatile = json!({});
		if role == RunKind::Participant {
			let revision = state.task(auth.task_id)?.task.current_goal_revision;
			if progress.more.recalled != Some(revision) {
				// The first request has no provider report yet. Budget the actual
				// prefix conservatively, including tools and newly appended history.
				let prefix = if state.memory.is_empty() {
					0
				} else {
					serde_json::to_vec(&(&task, &summary, &history, &tools))?
						.len()
						.saturating_add(binding.instructions.len())
						.saturating_add(brief::role(role).len())
						.saturating_add(brief::DATA_RULE.len())
						.saturating_add(256)
				};
				let used = prefix.max(progress.more.prompt_tokens.unwrap_or_default() as usize);
				let room = binding
					.context_window
					.saturating_sub(used)
					.saturating_sub(binding.max_output_tokens.unwrap_or(1024) as usize);
				if let Some(recall) = state.recall(auth, room, now)? {
					volatile = recall;
				}
				progress.more.recalled = Some(revision);
			}
		}
		let mut content_parts = Vec::new();
		let mut media_anchors = std::collections::BTreeMap::new();
		for message in &history {
			for anchored in message.anchored_media() {
				if !accepts_images && !anchored.reference.audio {
					let index = content_parts.len();
					content_parts.push(anchored.reference.omission(MediaOmission::Unsupported));
					media_anchors.insert(anchored.key, index..index + 1);
				} else if let Some(part) = resolved_media.get(&anchored.key) {
					let index = content_parts.len();
					content_parts.push(part.clone());
					media_anchors.insert(anchored.key, index..index + 1);
				}
			}
		}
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
				volatile: volatile.to_string(),
				harness: None,
			}),
			tools,
			input_format: binding.input_format,
			max_output_tokens: binding.max_output_tokens,
			response_format: (role == RunKind::Dreaming).then(Extraction::response_format),
			content_parts,
			media_anchors,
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
		progress.more.prompt_tokens = response.reported.input_tokens;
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

/// Give Dreaming identifiers to propose changes without forwarding whole
/// instructions, credentials, or conversations from unrelated Tasks.
fn review_targets(state: &WorkspaceState) -> Vec<serde_json::Value> {
	let mut targets = Vec::new();
	for duty in state.duties.duties.values().take(8) {
		targets.push(json!({"kind":"duty","id":duty.id,"title":duty.definition.title}));
	}
	for agent in state.registry.current_agents().into_iter().take(8) {
		targets.push(
			json!({"kind":"agent","id":agent.definition.agent.agent_id,"name":agent.definition.name}),
		);
	}
	for skill in state.registry.current_skills().into_iter().take(8) {
		targets.push(json!({"kind":"skill","id":skill.definition.id}));
	}
	let mut seen = std::collections::BTreeMap::new();
	for task in state.tasks.values() {
		let names: std::collections::BTreeSet<_> = task
			.specialists
			.values()
			.map(|s| s.name.trim().to_lowercase())
			.collect();
		for name in names {
			*seen.entry(name).or_insert(0usize) += 1;
		}
	}
	for (name, count) in seen.into_iter().filter(|(_, count)| *count >= 2).take(8) {
		targets.push(json!({"kind":"new_agent","name":name,"tasks":count}));
	}
	targets
}
