use super::*;
use aidash_domain::{
	CandidateId, CandidateStatus, RunPhase,
	budgets::Room,
	candidate::{self, AfterAnswer, GapAnswer, Submission, Submitted},
	ids::GoalRevision,
	judgment::{Applied, AttemptState, Verdict},
	message::NewMessage,
	task::{GoalChange, GoalText, MoreRoom, help::HelpStatus},
};

impl WorkspaceState {
	pub fn revise_goal(
		&mut self,
		id: TaskId,
		person: IdentityId,
		expected: GoalRevision,
		text: GoalText,
		now: DateTime<Utc>,
	) -> Result<GoalChange> {
		let by = self.access(person)?;
		let state = self.task_mut(id)?;
		let current = state.goals.last().ok_or_else(|| missing("Goal"))?;
		let change = state.task.revise_goal(current, by, expected, text, now)?;
		if let GoalChange::Revised(goal) = &change {
			candidate::invalidate_former(&mut state.candidates, goal);
			state.discard_superseded(now);
			for request in &mut state.help {
				request.status = HelpStatus::Dropped
			}
			state.goals.push(goal.clone());
			state.announce(Message::of_goal(Uuid::new_v4().into(), &state.task, goal));
			self.advance(id, now)?;
		}
		Ok(change)
	}

	/// Replaces the exact observed candidate or returns the current id.
	/// The repository holds the Task lock through submission and judge scheduling.
	pub fn submit(
		&mut self,
		auth: RunAuthority,
		new: Submission,
		now: DateTime<Utc>,
	) -> Result<Submitted> {
		let run = self.participant(auth, now)?.clone();
		let state = self.task_mut(auth.task_id)?;
		let active = candidate::active(&state.task, &state.candidates).map(|c| c.id);
		if new.goal_revision != state.task.current_goal_revision
			|| (new.replaces.is_some() && new.replaces != active)
		{
			return Err(Error::StaleCandidate {
				current: active,
				goal_revision: state.task.current_goal_revision,
			});
		}
		if state
			.candidates
			.iter()
			.any(|c| c.id == new.id && c.status == CandidateStatus::Superseded)
		{
			return Err(Error::Conflict("Candidate ID already used".into()));
		}
		if new
			.artifact_versions
			.iter()
			.any(|r| state.withdrawn.contains(r))
		{
			return Err(missing("Artifact"));
		}
		let mut candidates = state.candidates.clone();
		let outcome = candidate::submit(
			&state.task,
			&mut candidates,
			new,
			&run,
			&auth,
			&state.artifacts,
			now,
		)?;
		if let Submitted::Pending(id) | Submitted::Queued(id) = outcome {
			if state.candidates.iter().any(|c| c.id == id) {
				return Err(Error::Conflict("Candidate ID already used".into()));
			}
			state.candidates = candidates;
			state.discard_superseded(now);
			let posted = state.candidates.last().expect("new submission");
			state.announce(Message::of_candidate(
				Uuid::new_v4().into(),
				&state.task,
				posted,
			));
			self.advance(auth.task_id, now)?;
		}
		Ok(outcome)
	}

	pub fn answer_gap(
		&mut self,
		id: TaskId,
		person: IdentityId,
		candidate: CandidateId,
		answer: GapAnswer,
		now: DateTime<Utc>,
	) -> Result<AfterAnswer> {
		let by = self.access(person)?;
		let state = self.task_mut(id)?;
		let result =
			candidate::answer_gap(&state.task, &mut state.candidates, candidate, by, &answer)?;
		if matches!(result, AfterAnswer::JudgeAgain(_)) {
			let judge = state
				.judgments
				.iter()
				.rev()
				.find(|a| {
					a.candidate_id == candidate
						&& a.state == AttemptState::Adopted
						&& matches!(a.verdict, Some(Verdict::NeedsHuman { .. }))
				})
				.ok_or_else(|| missing("Judgment question"))?;
			let context = state
				.contexts
				.entry(judge.judge_run_id)
				.or_insert_with(|| serde_json::json!({}));
			context
				.as_object_mut()
				.ok_or_else(|| Error::Invalid("Invalid judgment context".into()))?
				.insert("clarification".into(), serde_json::to_value(&answer)?);
			if state.task.status == TaskStatus::WaitingForHuman {
				state.task.go_on(by, MoreRoom::default(), now)?;
			}
		}
		let (GapAnswer::Preference(body)
		| GapAnswer::Information(body)
		| GapAnswer::AcceptsAsIs(body)) = answer;
		self.post_person(
			person,
			id,
			NewMessage {
				id: Uuid::new_v4().into(),
				reply_to: None,
				board_kind: None,
				body,
				artifact_refs: vec![],
			},
			now,
		)?;
		self.advance(id, now)?;
		Ok(result)
	}
	pub fn withdraw_artifact(
		&mut self,
		id: TaskId,
		person: IdentityId,
		version: ArtifactVersionRef,
		now: DateTime<Utc>,
	) -> Result<()> {
		let by = self.access(person)?;
		let state = self.task_mut(id)?;
		by.require_requester_or_owner(state.task.requester_identity_id)?;
		if !state.artifacts.iter().any(|a| a.reference() == version) {
			return Err(missing("Artifact"));
		}
		state.withdrawn.insert(version);
		for candidate in &mut state.candidates {
			if candidate.artifact_versions.contains(&version)
				&& matches!(
					candidate.status,
					CandidateStatus::Queued
						| CandidateStatus::PendingJudgment
						| CandidateStatus::NeedsHumanDecision
				) {
				candidate.status = CandidateStatus::Superseded;
			}
		}
		state.discard_superseded(now);
		candidate::promote_next(&state.task, &mut state.candidates);
		self.advance(id, now)
	}
	pub fn verdict(
		&mut self,
		auth: RunAuthority,
		verdict: Verdict,
		now: DateTime<Utc>,
	) -> Result<Applied> {
		let run = self.admit(auth, now)?.clone();
		let state = self.task_mut(auth.task_id)?;
		let attempt = state
			.judgments
			.iter_mut()
			.find(|a| a.judge_run_id == run.id && a.is_open())
			.ok_or_else(|| missing("Judgment"))?;
		let candidate = state
			.candidates
			.iter()
			.find(|c| c.id == attempt.candidate_id)
			.ok_or_else(|| missing("Candidate"))?;
		if attempt.state == AttemptState::Investigating {
			attempt.record(&run, &auth, candidate, verdict, now)?;
		}
		self.apply_recorded(auth.task_id, run.id, now)
	}
	/// A recovered recorded verdict requires no second model call.
	pub fn apply_recorded(
		&mut self,
		id: TaskId,
		judge: RunId,
		now: DateTime<Utc>,
	) -> Result<Applied> {
		let state = self.task_mut(id)?;
		let attempt = state
			.judgments
			.iter_mut()
			.find(|a| a.judge_run_id == judge)
			.ok_or_else(|| missing("Judgment"))?;
		let candidate = state
			.candidates
			.iter()
			.find(|c| c.id == attempt.candidate_id)
			.ok_or_else(|| missing("Candidate"))?;
		if attempt.state == AttemptState::VerdictRecorded
			&& candidate.artifact_versions.iter().any(|v| {
				state.withdrawn.contains(v) || !state.artifacts.iter().any(|a| a.reference() == *v)
			}) {
			return Err(missing("Submitted Artifact"));
		}
		let applied = attempt.apply(&mut state.task, &mut state.candidates, now)?;
		if applied == Applied::Repeated {
			return Ok(applied);
		}
		state
			.runs
			.get_mut(&judge)
			.ok_or_else(|| missing("Judge"))?
			.wind_down();
		state.cleanup(judge, now);
		match &applied {
			Applied::Completed => state.end_all(now),
			Applied::Defects { defects, .. } => {
				for defect in defects {
					state.announce(Message::of_defect(
						Uuid::new_v4().into(),
						&state.task,
						judge,
						defect,
						now,
					));
				}
			}
			Applied::AskHuman { question, next } => {
				if next.is_none() {
					state.pause(question, now)?
				} else {
					state.question(question, now)
				}
			}
			Applied::Discarded | Applied::Repeated => {}
		}
		self.advance(id, now)?;
		Ok(applied)
	}
}

impl TaskState {
	/// Only structured answers to this submission's questions may be sent to
	/// a new judge. A person's acceptance is just a Message in the thread.
	pub fn clarifications(&self, id: CandidateId) -> Result<Vec<(String, GapAnswer)>> {
		let mut answers = Vec::new();
		for attempt in self.judgments.iter().filter(|a| {
			a.candidate_id == id
				&& a.goal_revision == self.task.current_goal_revision
				&& a.state == AttemptState::Adopted
		}) {
			if let Some(Verdict::NeedsHuman { question, .. }) = &attempt.verdict
				&& let Some(answer) = self
					.contexts
					.get(&attempt.judge_run_id)
					.and_then(|v| v.get("clarification"))
			{
				let answer = serde_json::from_value(answer.clone())?;
				if !matches!(answer, GapAnswer::AcceptsAsIs(_)) {
					answers.push((question.clone(), answer));
				}
			}
		}
		Ok(answers)
	}

	pub(super) fn pause(&mut self, question: &str, now: DateTime<Utc>) -> Result<()> {
		self.task
			.ask_requester(now)
			.map_err(aidash_domain::Error::from)?;
		self.question(question, now);
		for run in self
			.runs
			.values_mut()
			.filter(|r| r.phase == RunPhase::Running)
		{
			run.phase = RunPhase::Ready;
			run.lease_holder_worker_id = None;
			run.lease_expires_at = None;
			crate::egress::revoke_stale(&mut self.grants, run, now);
		}
		Ok(())
	}
	fn discard_superseded(&mut self, now: DateTime<Utc>) {
		let mut discarded = Vec::new();
		for attempt in &mut self.judgments {
			if attempt.is_open()
				&& self.candidates.iter().any(|c| {
					c.id == attempt.candidate_id && c.status == CandidateStatus::Superseded
				}) {
				attempt.state = AttemptState::Discarded;
				attempt.settled_at = Some(now);
				discarded.push(attempt.judge_run_id);
			}
		}
		for id in discarded {
			self.runs.get_mut(&id).expect("judge Run").stop();
			self.cleanup(id, now);
		}
	}

	pub(super) fn schedule_judge(&mut self, room: Room, now: DateTime<Utc>) -> Result<()> {
		if self.judgments.iter().any(JudgmentAttempt::is_open) {
			return Ok(());
		}
		if self.task.started_judgment_attempts >= self.task.max_judgment_attempts {
			return self.pause(
				"The judgment limit was reached. Allow more attempts or revise the Goal?",
				now,
			);
		}
		let Some(active) = candidate::active(&self.task, &self.candidates) else {
			return Ok(());
		};
		if !room.for_judge {
			return Ok(());
		}
		let id = Uuid::new_v4().into();
		let attempt = JudgmentAttempt::begin(
			Uuid::new_v4().into(),
			&mut self.task,
			active,
			&self.judgments,
			id,
			now,
		)?;
		let judge = TaskRun::ready(
			id,
			&self.task,
			RunKind::GoalJudge,
			AgentRef {
				agent_id: "goal-judge".into(),
				agent_version: "1.0.0".into(),
			},
			now,
		);
		self.insert_run(judge);
		self.judgments.push(attempt);
		Ok(())
	}
}
