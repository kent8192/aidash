//! How a turn ends and what the Run does next.
use super::*;
use crate::{
	coordination,
	execution::{RETRY, UNBOUND_RETRY},
};
use aidash_domain::{
	external_agent::DispatchProof,
	provider::{
		strip_nul_text,
		usage::{ProviderIdentity, ReportedUsage},
	},
};
use chrono::Duration;

/// How long another execution waits for the report of a turn that its Worker left. The Pod saves its
/// archives for up to a minute after it is told to stop.
const REPORT_GRACE: Duration = Duration::seconds(90);
/// So many turns in a row may break off before the Run fails.
const MOST_BROKEN: u32 = 5;

/// What a job says at its end.
#[derive(Debug, Clone, Deserialize)]
pub struct Completion {
	pub reply: Report,
	/// The archives that could not be saved, of `session`, `work` and `profile`.
	#[serde(default)]
	pub write_back_failed: Vec<String>,
}

/// Token and prompt-cache usage reported on an External Agent turn's `/complete` reply
/// (ADR 0298; mirrors `aidash_runner_protocol::job::AcpTurnUsage` without adding a crate edge).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TurnUsage {
	pub input_tokens: u64,
	#[serde(default)]
	pub cache_read_tokens: u64,
	#[serde(default)]
	pub cache_write_tokens: u64,
	pub output_tokens: u64,
	#[serde(default)]
	pub thinking_tokens: u64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Report {
	#[serde(flatten)]
	pub outcome: Outcome,
	#[serde(default)]
	pub session: Option<String>,
	#[serde(default)]
	pub model: Option<String>,
	/// Absent if nobody knows.
	#[serde(default)]
	pub prompt_queued: Option<bool>,
	/// What the Agent said after its last tool call.
	#[serde(default)]
	pub final_text: Option<String>,
	/// Token and prompt-cache usage accumulated during this turn (ADR 0298).
	#[serde(default)]
	pub usage: Option<TurnUsage>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Outcome {
	Cancelled,
	Stopped {
		reason: String,
	},
	Failed {
		reason: String,
		#[serde(default)]
		resets_at_unix: Option<i64>,
		#[serde(default)]
		retry_after_secs: Option<u64>,
	},
	/// A job that took no turn.
	#[serde(other)]
	Other,
}

#[derive(Clone)]
enum End {
	Reported(Box<Completion>),
	/// Its job never started.
	Unsent,
	/// Its job ended without a word.
	Lost,
}

/// Take in how a turn ended and let the Run go on from there. A report that comes twice, or after
/// the Run was taken from its Worker, only completes the record.
pub async fn complete(
	outside: &mut OutsideTx,
	repo: &impl WorkspaceRepository,
	auth: RunAuthority,
	operation: OperationId,
	completion: Completion,
) -> Result<()> {
	complete_with_quota(
		outside,
		repo,
		auth,
		operation,
		completion,
		aidash_domain::CheckpointPolicy::default().quota_bytes,
	)
	.await
}

/// Same as [`complete`], persisting the Deployment's configured `quota_bytes` into
/// the Run's kept `RunEnvironment` (ADR 0295 R2-L1).
///
/// Only closes the turn into `exchange.ended`; the Worker's `converse` loop settles the
/// transition so any wait suspends and checkpoints the Execution Pod before releasing the lease.
pub async fn complete_with_quota(
	outside: &mut OutsideTx,
	repo: &impl WorkspaceRepository,
	auth: RunAuthority,
	operation: OperationId,
	completion: Completion,
	quota_bytes: u64,
) -> Result<()> {
	repo.transact_task(
		outside,
		auth.workspace_id,
		auth.task_id,
		move |state, now| {
			close(
				state,
				auth,
				operation,
				End::Reported(Box::new(completion)),
				quota_bytes,
				now,
			)
		},
	)
	.await
}

/// The turn's job is over. Usually its report has closed the turn before.
pub(crate) async fn returned(
	outside: &mut OutsideTx,
	repo: &impl WorkspaceRepository,
	auth: RunAuthority,
	operation: OperationId,
	was_sent: bool,
) -> Result<()> {
	let end = if was_sent { End::Lost } else { End::Unsent };
	let quota_bytes = aidash_domain::CheckpointPolicy::default().quota_bytes;
	repo.transact_task(
		outside,
		auth.workspace_id,
		auth.task_id,
		move |state, now| close(state, auth, operation, end, quota_bytes, now),
	)
	.await
}

fn close(
	state: &mut WorkspaceState,
	auth: RunAuthority,
	operation: OperationId,
	end: End,
	quota_bytes: u64,
	now: DateTime<Utc>,
) -> Result<()> {
	let mut exchange = Exchange::load(state, auth)?;
	let Some(mut open) = exchange.open.take_if(|open| open.operation == operation) else {
		return Ok(());
	};
	let is_unsent = matches!(end, End::Unsent);
	let was_lost = matches!(end, End::Lost);
	if let Some((_, size)) = open.context
		&& size > 0
	{
		exchange.context_window = usize::try_from(size).ok();
	}
	open.record_deferral_latency(now);
	let had_gateway = open.had_gateway_attempts || !open.active_gateway_attempts.is_empty();
	for &id in &open.active_gateway_attempts {
		dispatch::settle(
			state,
			id,
			aidash_domain::provider::usage::UsageOutcome::Unknown,
			now,
		)?;
	}
	let completion = match end {
		End::Reported(completion) => Some(*completion),
		End::Unsent | End::Lost => None,
	};
	let proof = if is_unsent {
		DispatchProof::ProvenUnqueued
	} else {
		DispatchProof::from_observation(completion.as_ref().and_then(|c| c.reply.prompt_queued))
	};
	let never_left = proof == DispatchProof::ProvenUnqueued;
	let reported_model = completion
		.as_ref()
		.and_then(|c| c.reply.model.as_deref())
		.map(str::trim)
		.filter(|model| !model.is_empty())
		.map(str::to_owned)
		.or_else(|| open.model.clone());
	// Record harness-reported turn usage only when no Egress gateway sub-attempts fired
	// during this turn so gateway-metered turns are never double-counted (ADR 0298).
	let turn_usage = (!never_left && !had_gateway)
		.then(|| completion.as_ref().and_then(|c| c.reply.usage))
		.flatten();
	if !(never_left && state.release_unsent(attempt(operation), now)?) {
		let reported = match turn_usage {
			Some(u) => ReportedUsage {
				input_tokens: Some(u.input_tokens),
				cache_read_tokens: Some(u.cache_read_tokens),
				cache_write_tokens: (u.cache_write_tokens > 0).then_some(u.cache_write_tokens),
				output_tokens: Some(u.output_tokens),
				reasoning_tokens: (u.thinking_tokens > 0).then_some(u.thinking_tokens),
				provider_identity: reported_model.map(|reported_model| ProviderIdentity {
					reported_model: Some(reported_model),
					..Default::default()
				}),
				..Default::default()
			},
			None => ReportedUsage::default(),
		};
		// What the turn cost stands in the attempts of its own requests, or a plan covers it.
		state.record_usage(attempt(operation), reported, now)?;
	}

	let is_saved = |archive: &str| {
		completion
			.as_ref()
			.is_some_and(|c| !c.write_back_failed.iter().any(|failed| failed == archive))
	};
	let work_write_back_failed = completion
		.as_ref()
		.is_some_and(|c| c.write_back_failed.iter().any(|failed| failed == "work"));
	let has_pending_work = open.pending_work.is_some();
	let (saves_session, saves_work) = (is_saved("session"), is_saved("work") && has_pending_work);
	let (mut outcome, mut session, mut words) = (None, None, String::new());
	if let Some(Completion { reply, .. }) = completion {
		open.model = reply.model.or(open.model);
		session = reply.session;
		words = reply.final_text.unwrap_or_default();
		strip_nul_text(&mut words);
		outcome = Some(reply.outcome);
	}
	let cancelled = was_lost
		|| matches!(outcome, Some(Outcome::Cancelled))
		|| matches!(&outcome, Some(Outcome::Stopped { reason } | Outcome::Failed { reason, .. }) if reason == "cancelled");
	let reconsider = cancelled
		&& open.urgent_cancel.is_some_and(|intent| {
			intent.generation == auth.generation
				&& open.generation == auth.generation
				&& intent.operation == operation
				&& state.tasks[&auth.task_id]
					.inboxes
					.get(&auth.run_id)
					.is_some_and(|inbox| inbox.interruptions.contains_key(&intent.notice_id))
		});
	if reconsider {
		words.clear();
		outcome = Some(Outcome::Cancelled);
	}
	let restoration_failed = failed_for(outcome.as_ref()) == Some("restoration_unsupported");
	if restoration_failed {
		session = None;
	}
	// The next turn goes on from what is saved, so what is saved decides what has been told.
	let knows_it = proof == DispatchProof::Queued && saves_session && session.is_some();
	if let Some(id) = session.filter(|_| knows_it) {
		exchange.restore_input = std::mem::take(&mut open.parts);
		exchange.session = Some(Session {
			id,
			engine: open.agent.engine(),
			goal: open.goal,
			saved_by: operation,
		});
	} else {
		if reconsider || restoration_failed {
			exchange.session = None;
			exchange.restore_input.append(&mut open.parts);
			open.parts = std::mem::take(&mut exchange.restore_input);
		}
		open.parts.append(&mut exchange.parts);
		exchange.parts = std::mem::take(&mut open.parts);
	}
	let mut copies = WorkCheckpoints::load(state.task(auth.task_id)?, auth.run_id)?;
	let mut saved_work_copy = None;
	let mut failed_work_save = false;
	if let Some(copy) = open.pending_work.take().filter(|_| saves_work) {
		saved_work_copy = Some((copy.saved_at, copy.size));
		copies.commit(copy);
		exchange.work = Some(operation);
	} else if !never_left
		&& (work_write_back_failed || has_pending_work || (was_lost && copies.latest.is_some()))
	{
		copies.failed_at = Some(now);
		failed_work_save = true;
	}
	state
		.task_mut(auth.task_id)?
		.keep(auth.run_id, CHECKPOINTS, &copies)?;
	if let Some((saved_at, size)) = saved_work_copy {
		state.record_acp_work_saved(
			auth,
			saved_at,
			size,
			copies.retained_bytes(),
			quota_bytes,
			now,
		)?;
	} else if failed_work_save {
		state.record_acp_work_failed(auth, now)?;
	}
	// When the turn runs in the Execution Pod without legacy `archives/work`, `/work` is
	// checkpointed by the Worker via `ScratchStorage` rather than uploaded by `aidash-acp`.
	let work_ok = !work_write_back_failed && (!has_pending_work || saves_work);
	let is_whole = knows_it && work_ok;
	if !(never_left || is_whole || reconsider) {
		exchange.parts.push(note(json!({
			"previous_turn_broke_off": true,
			"session_saved": knows_it,
			"work_saved": work_ok,
			"message": "What the previous turn did with its tools has happened. Read the Board before you repeat anything. Files changed in /work since the last saved copy may be missing.",
		})));
	}
	record(
		state,
		auth,
		&open,
		outcome.as_ref(),
		turn_usage,
		is_unsent,
		now,
	)?;
	if !is_unsent {
		exchange.completed_turns = exchange.completed_turns.saturating_add(1);
		// H-R2-03 & H-R4-02: Only advance `synced_turns` when the turn completed cleanly without
		// loss AND either uploaded legacy `/work` or still belongs to the currently admitted
		// execution lease. A late `/complete` arriving from an earlier generation after a
		// replacement Worker already ran `recovery::restore()` must close conversation/billing
		// state without advancing `synced_turns` past the restored Scratch checkpoint.
		let current_lease_active =
			open.generation == auth.generation && state.admit(auth, now).is_ok();
		if is_whole && outcome.is_some() && (saves_work || current_lease_active) {
			exchange.synced_turns = exchange.completed_turns;
		}
		exchange.ended = Some(Ended {
			reconsider,
			generation: open.generation,
			outcome,
			words,
			parting: open.parting,
		});
	}
	exchange.save(state, auth)
}

fn failed_for(outcome: Option<&Outcome>) -> Option<&str> {
	match outcome {
		Some(Outcome::Failed { reason, .. }) => Some(reason),
		_ => None,
	}
}

fn record(
	state: &mut WorkspaceState,
	auth: RunAuthority,
	open: &Open,
	outcome: Option<&Outcome>,
	turn_usage: Option<TurnUsage>,
	is_unsent: bool,
	now: DateTime<Utc>,
) -> Result<()> {
	// A Run whose engine was replaced meanwhile takes no ACP turns any more.
	let run = state.task(auth.task_id)?.run(auth.run_id)?;
	if !state.harness_kind(run)?.is_external() {
		return Ok(());
	}
	let status = match outcome {
		Some(Outcome::Stopped { reason }) => match reason.as_str() {
			"end_turn" => "completed".into(),
			"cancelled" | "refusal" => reason.clone(),
			reason => format!("stopped: {reason}"),
		},
		Some(Outcome::Failed { reason, .. }) => format!("failed: {reason}"),
		Some(Outcome::Cancelled) => "cancelled".into(),
		Some(Outcome::Other) => "failed: no turn".into(),
		None if is_unsent => "failed: not sent".into(),
		None => "failed: lost".into(),
	};
	let mut payload = Map::from_iter([("operation_id".to_owned(), json!(open.operation))]);
	if let Some(intent) = open.urgent_cancel {
		payload.insert("urgent_cancel".into(), json!(intent));
	}
	if open.deferred_urgent_count > 0 {
		payload.insert(
			"deferred_urgent_count".into(),
			json!(open.deferred_urgent_count),
		);
		payload.insert(
			"deferral_latency_ms".into(),
			json!(open.deferral_latency_ms),
		);
	}
	if let Some((used, size)) = open.context {
		payload.insert("context_used".into(), json!(used));
		payload.insert("context_size".into(), json!(size));
	}
	if let Some(u) = turn_usage {
		payload.insert("cache_read_tokens".into(), json!(u.cache_read_tokens));
		if u.cache_write_tokens > 0 {
			payload.insert("cache_write_tokens".into(), json!(u.cache_write_tokens));
		}
		if u.thinking_tokens > 0 {
			payload.insert("thinking_tokens".into(), json!(u.thinking_tokens));
		}
	}
	let usage = turn_usage.map_or_else(ActivityUsage::default, |u| ActivityUsage {
		input_tokens: Some(u.input_tokens),
		output_tokens: Some(u.output_tokens),
		cost_nanocredits: None,
		source_bytes_read: 0,
	});
	state.record_activity(
		auth.task_id,
		auth.run_id,
		NewActivity {
			kind: RunActivityKind::AcpTurnFinished,
			label: open.model_name(),
			status: Some(status),
			started_at: open.started_at,
			finished_at: Some(now),
			usage,
			payload,
		},
	)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SettleOutcome {
	/// The Run stays leased and should take another turn.
	Continue,
	/// The Run reached a terminal or already-released phase.
	Ended,
	/// Settling would enter a non-terminal wait; suspend and checkpoint the Execution Pod first.
	NeedsSave,
}

/// Act on the last turn when it either continues or ends terminally, without releasing the lease
/// into a wait before the Execution Pod is suspended and checkpointed.
pub(crate) async fn settle_if_no_wait(
	outside: &mut OutsideTx,
	repo: &impl WorkspaceRepository,
	auth: RunAuthority,
) -> Result<SettleOutcome> {
	run_settle(outside, repo, auth, false).await
}

/// Act on the last turn unconditionally (used in direct unit tests without a Worker).
#[cfg(test)]
pub(crate) async fn settle(
	outside: &mut OutsideTx,
	repo: &impl WorkspaceRepository,
	auth: RunAuthority,
) -> Result<bool> {
	Ok(run_settle(outside, repo, auth, true).await? == SettleOutcome::Continue)
}

/// Commit a post-suspend release checkpoint together with the pending wait transition and Pod leave
/// intent. Returns whether the Run has reached a terminal phase.
pub(crate) async fn commit_wait_with_checkpoint(
	outside: &mut OutsideTx,
	repo: &impl WorkspaceRepository,
	auth: RunAuthority,
	copy: Option<aidash_domain::CheckpointRecord>,
	leave_how: aidash_domain::PodLeave,
	quota_bytes: u64,
) -> Result<bool> {
	let apply = move |state: &mut WorkspaceState, now: DateTime<Utc>| -> Result<bool> {
		if let Some(copy) = &copy {
			state.commit_checkpoint_with_quota(auth, copy.clone(), quota_bytes, now)?;
		}
		// M-R2-08: Handle business refusals (such as `CircularWait` when two Runs concurrently
		// prepared mutual peer waits) inside the same transaction so the post-suspend checkpoint,
		// refusal notice, Yield, and Pod leave intent commit atomically instead of rolling back.
		let outcome = match decide_outcome(state, auth, now, true) {
			Ok(outcome) => outcome,
			Err(error) => {
				let refusal = coordination::refused(error)?;
				let goes_on = refuse(state, auth, refusal, now)?;
				if goes_on {
					SettleOutcome::Continue
				} else {
					SettleOutcome::Ended
				}
			}
		};
		let ended = state
			.task(auth.task_id)?
			.run(auth.run_id)?
			.phase
			.has_ended();
		if outcome == SettleOutcome::Continue && !ended {
			// The Execution Pod is already suspended for this generation (e.g. a peer wait
			// resolved or was refused while checkpointing); yield so the next generation rebinds
			// it cleanly.
			state.leave(auth, Leave::Yield, now)?;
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
	};
	let in_task = apply.clone();
	let committed = repo
		.transact_task(
			outside,
			auth.workspace_id,
			auth.task_id,
			move |state, now| {
				if matches!(
					Exchange::load(state, auth)?
						.ended
						.and_then(|turn| turn.parting),
					Some(Parting::Event { .. })
				) {
					return Ok(None);
				}
				in_task(state, now).map(Some)
			},
		)
		.await;
	match committed {
		Ok(None) => repo.transact(outside, auth.workspace_id, apply).await,
		Ok(Some(ended)) => Ok(ended),
		Err(error) => Err(error),
	}
}

async fn run_settle(
	outside: &mut OutsideTx,
	repo: &impl WorkspaceRepository,
	auth: RunAuthority,
	allow_wait: bool,
) -> Result<SettleOutcome> {
	let decided = repo
		.transact_task(
			outside,
			auth.workspace_id,
			auth.task_id,
			move |state, now| {
				if matches!(
					Exchange::load(state, auth)?
						.ended
						.and_then(|turn| turn.parting),
					Some(Parting::Event { .. })
				) {
					if !allow_wait {
						return Ok(Some(SettleOutcome::NeedsSave));
					}
					return Ok(None);
				}
				decide_outcome(state, auth, now, allow_wait).map(Some)
			},
		)
		.await;
	let decided = match decided {
		Ok(None) => {
			repo.transact(outside, auth.workspace_id, |state, now| {
				decide_outcome(state, auth, now, allow_wait)
			})
			.await
		}
		Ok(Some(value)) => Ok(value),
		Err(error) => Err(error),
	};
	match decided {
		Err(error) => {
			let refusal = coordination::refused(error)?;
			let goes_on = repo
				.transact_task(
					outside,
					auth.workspace_id,
					auth.task_id,
					move |state, now| refuse(state, auth, refusal, now),
				)
				.await?;
			Ok(if goes_on {
				SettleOutcome::Continue
			} else {
				SettleOutcome::Ended
			})
		}
		decided => decided,
	}
}

fn decide_outcome(
	state: &mut WorkspaceState,
	auth: RunAuthority,
	now: DateTime<Utc>,
	allow_wait: bool,
) -> Result<SettleOutcome> {
	if coordination::let_go(state, auth)? {
		return Ok(SettleOutcome::Ended);
	}
	state.admit(auth, now)?;
	let mut exchange = Exchange::load(state, auth)?;
	if let Some(open) = &mut exchange.open {
		if open.generation == auth.generation {
			// A report that was sent twice, while the Worker is a turn further.
			return Ok(SettleOutcome::Continue);
		}
		let since = *open.orphaned_at.get_or_insert(now);
		let operation = open.operation;
		let left = since + REPORT_GRACE - now;
		if left > Duration::zero() {
			if !allow_wait {
				return Ok(SettleOutcome::NeedsSave);
			}
			exchange.save(state, auth)?;
			state.wait_model_retry(auth, left, now)?;
			return Ok(SettleOutcome::Ended);
		}
		close(
			state,
			auth,
			operation,
			End::Lost,
			aidash_domain::CheckpointPolicy::default().quota_bytes,
			now,
		)?;
		exchange = Exchange::load(state, auth)?;
	}
	let Some(ended_ref) = exchange.ended.as_ref() else {
		return Ok(SettleOutcome::Continue);
	};
	if !allow_wait
		&& let Some(parting) = &ended_ref.parting
		&& !matches!(parting, Parting::Retire)
	{
		return Ok(SettleOutcome::NeedsSave);
	}
	let is_of_this_execution = ended_ref.generation == auth.generation;
	let ended_end_turn = is_of_this_execution
		&& matches!(&ended_ref.outcome, Some(Outcome::Stopped { reason }) if reason == "end_turn");

	if let Some(parting) = ended_ref.parting.clone() {
		let ended = exchange.ended.take().expect("checked above");
		if ended_end_turn {
			state.note_inference_completed(auth, now)?;
		}
		exchange.broken = 0;
		match parting {
			Parting::PeerWait { registration } => {
				match state.commit_peer_wait(auth, registration, now)? {
					aidash_domain::PeerWaitOutcome::Waiting(_) => {
						exchange.save(state, auth)?;
						return Ok(SettleOutcome::Ended);
					}
					aidash_domain::PeerWaitOutcome::Resolved(reason) => {
						exchange
							.parts
							.push(brief::resolved(None, serde_json::to_value(reason)?));
						exchange.save(state, auth)?;
						return Ok(SettleOutcome::Continue);
					}
				}
			}
			other => {
				exchange.question = other.question();
				exchange.save(state, auth)?;
				other.leave(state, auth, now)?;
				let _ = ended;
				return Ok(SettleOutcome::Ended);
			}
		}
	}

	let next = match &ended_ref.outcome {
		_ if ended_ref.reconsider => Next::Again,
		Some(Outcome::Stopped { reason }) if reason == "end_turn" => {
			let ended = exchange.ended.take().expect("checked above");
			if ended_end_turn {
				state.note_inference_completed(auth, now)?;
			}
			exchange.broken = 0;
			if state.admit(auth, now)?.role_kind == RunKind::Participant
				&& state.has_retirement_blocking_news(auth, now)?
			{
				exchange.save(state, auth)?;
				return Ok(SettleOutcome::Continue);
			}
			exchange.save(state, auth)?;
			if finish(state, auth, &ended.words, now)? {
				return Ok(SettleOutcome::Ended);
			}
			let content = json!({"error":coordination::NO_VERDICT});
			exchange.parts.push(brief::data(Source::Step, content));
			exchange.save(state, auth)?;
			return Ok(SettleOutcome::Continue);
		}
		outcome
			if matches!(
				failed_for(outcome.as_ref()),
				Some("harness_not_isolated" | "credentials_not_isolated")
			) =>
		{
			Next::Fail
		}
		// The execution that it failed in is over, and so is what held that one up.
		_ if !is_of_this_execution => Next::Again,
		outcome => Next::after(outcome.as_ref()),
	};
	let broken_after = if next == Next::Broken {
		exchange.broken + 1
	} else {
		0
	};
	let is_beyond_repair = next == Next::Fail || broken_after >= MOST_BROKEN;
	let will_wait = !is_beyond_repair && next != Next::Again;
	if will_wait && !allow_wait {
		return Ok(SettleOutcome::NeedsSave);
	}
	let _ended = exchange.ended.take().expect("checked above");
	exchange.broken = broken_after;
	exchange.save(state, auth)?;
	if is_beyond_repair {
		state.leave(auth, Leave::Failed, now)?;
		return Ok(SettleOutcome::Ended);
	}
	match next {
		Next::Again => return Ok(SettleOutcome::Continue),
		Next::Retry(delay) => state.wait_model_retry(auth, delay, now)?,
		Next::Allowance(resets_at) => state.wait_allowance(auth, resets_at, now)?,
		Next::Unbound => {
			if !state.wait_model_unbound(auth, now)? {
				state.wait_model_retry(auth, UNBOUND_RETRY, now)?;
			}
		}
		Next::Broken | Next::Fail => state.wait_model_retry(auth, RETRY, now)?,
	}
	Ok(SettleOutcome::Ended)
}

/// The Agent ended its turn and nothing is open. `false` if a judge has not judged.
fn finish(
	state: &mut WorkspaceState,
	auth: RunAuthority,
	words: &str,
	now: DateTime<Utc>,
) -> Result<bool> {
	match state.admit(auth, now)?.role_kind {
		RunKind::GoalJudge => coordination::judge(state, auth, words, now),
		RunKind::Participant | RunKind::Dreaming => {
			coordination::depart(state, auth, words, now)?;
			Ok(true)
		}
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Next {
	Again,
	Retry(Duration),
	Allowance(DateTime<Utc>),
	/// Whoever pays has to be connected first.
	Unbound,
	Broken,
	Fail,
}

impl Next {
	fn after(outcome: Option<&Outcome>) -> Self {
		let (reason, resets_at, retry_after) = match outcome {
			Some(Outcome::Stopped { reason }) => (reason, None, None),
			Some(Outcome::Failed {
				reason,
				resets_at_unix,
				retry_after_secs,
			}) => (reason, *resets_at_unix, *retry_after_secs),
			Some(Outcome::Other | Outcome::Cancelled) | None => return Self::Broken,
		};
		match reason.as_str() {
			// Without its session it begins a new one.
			"max_tokens" | "max_turn_requests" | "timed_out" | "restoration_unsupported" => {
				Self::Again
			}
			"refusal"
			| "permission_mode_unavailable"
			| "unsupported_protocol"
			| "harness_not_isolated"
			| "credentials_not_isolated" => Self::Fail,
			"authentication_required"
			| "authentication_unavailable"
			| "interactive_authentication_required"
			| "api_key_required"
			| "api_key_rejected"
			| "model_unavailable"
			| "model_unconfirmed" => Self::Unbound,
			"allowance_exhausted" | "rate_limited" | "service_unavailable" => {
				if let Some(at) = resets_at.and_then(|at| DateTime::from_timestamp(at, 0)) {
					return Self::Allowance(at);
				}
				let delay = retry_after.map(|secs| {
					let secs = i64::try_from(secs).unwrap_or(i64::MAX);
					Duration::try_seconds(secs).unwrap_or(Duration::MAX)
				});
				Self::Retry(delay.unwrap_or(RETRY))
			}
			_ => Self::Broken,
		}
	}
}

/// What the last turn left could not be committed. The Agent learns why.
fn refuse(
	state: &mut WorkspaceState,
	auth: RunAuthority,
	refusal: Value,
	now: DateTime<Utc>,
) -> Result<bool> {
	state.admit(auth, now)?;
	let mut exchange = Exchange::load(state, auth)?;
	if exchange.ended.take().is_none() {
		return Err(Error::Conflict("no turn to act on".into()));
	}
	let content = json!({"answer_refused":refusal});
	exchange.parts.push(brief::data(Source::Step, content));
	exchange.broken += 1;
	let is_beyond_repair = exchange.broken >= MOST_BROKEN;
	exchange.save(state, auth)?;
	if is_beyond_repair {
		state.leave(auth, Leave::Failed, now)?;
	}
	Ok(!is_beyond_repair)
}
