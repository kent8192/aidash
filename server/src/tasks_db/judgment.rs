use super::*;
use aidash_domain::{
	CandidateStatus, CompletionCandidate, JudgmentAttempt, judgment::AttemptState,
};
use serde_json::{from_value, to_value};

pub(super) async fn load(
	tx: &mut Tx,
	state: &mut WorkspaceState,
	only: Option<TaskId>,
) -> Result<()> {
	let ws = state.workspace.id.get();
	let mut candidates = task_rows!(CompletionCandidates, field_task_id, tx, ws, only);
	candidates.sort_unstable_by_key(|r| (r.created_at, r.id));
	for row in candidates {
		state
			.task_mut(row.task_id.into())?
			.candidates
			.push(CompletionCandidate {
				id: row.id.into(),
				workspace_id: row.workspace_id.into(),
				task_id: row.task_id.into(),
				goal_revision: row.goal_revision.try_into()?,
				submitter_run_id: row.submitter_run_id.into(),
				content_fingerprint: row.content_fingerprint,
				answer_text: row.answer_text,
				artifact_versions: from_value(row.artifact_versions)?,
				status: row.status.parse()?,
				created_at: row.created_at,
			});
	}
	let mut attempts = task_rows!(JudgmentAttempts, field_task_id, tx, ws, only);
	attempts.sort_unstable_by_key(|r| r.attempt_number);
	for row in attempts {
		if row
			.defect_report
			.as_ref()
			.and_then(|v| v["verdict"].as_str())
			!= row.verdict.as_deref()
		{
			return Err(inconsistent());
		}
		let phase = match (row.discarded, row.finished_at, &row.verdict) {
			(true, _, _) => AttemptState::Discarded,
			(false, Some(_), None) => AttemptState::Inconclusive,
			(false, Some(_), Some(_)) => AttemptState::Adopted,
			(false, None, Some(_)) => AttemptState::VerdictRecorded,
			(false, None, None) => AttemptState::Investigating,
		};
		state
			.task_mut(row.task_id.into())?
			.judgments
			.push(JudgmentAttempt {
				id: row.id.into(),
				workspace_id: row.workspace_id.into(),
				task_id: row.task_id.into(),
				candidate_id: row.candidate_id.into(),
				goal_revision: row.goal_revision.try_into()?,
				judge_run_id: row.judge_run_id.into(),
				number: number(row.attempt_number)?,
				dispatches: number(row.dispatches)?,
				verdict: row.defect_report.map(from_value).transpose()?,
				state: phase,
				started_at: row.created_at,
				settled_at: row.finished_at,
			});
	}
	Ok(())
}

pub(super) async fn save(
	tx: &mut Tx,
	old: Option<&TaskState>,
	s: &TaskState,
	now: Time,
) -> Result<()> {
	// Release the unique pending slot before promoting a queued candidate
	// or inserting its replacement. The replacement FK is immediate.
	let mut replaced = None;
	let mut replacement = None;
	for pending in [false, true] {
		for (index, candidate) in s.candidates.iter().enumerate() {
			if (candidate.status == CandidateStatus::PendingJudgment) != pending {
				continue;
			}
			let prior = old.and_then(|p| p.candidates.get(index));
			if prior == Some(candidate) {
				continue;
			}
			let row = CompletionCandidates {
				id: candidate.id.get(),
				workspace_id: candidate.workspace_id.get(),
				task_id: candidate.task_id.get(),
				goal_revision: candidate.goal_revision.get(),
				submitter_run_id: candidate.submitter_run_id.get(),
				content_fingerprint: candidate.content_fingerprint.clone(),
				answer_text: candidate.answer_text.clone(),
				artifact_versions: to_value(&candidate.artifact_versions)?,
				status: candidate.status.to_string(),
				created_at: candidate.created_at,
				updated_at: now,
				superseded_by_id: None,
			};
			if let Some(prev) = prior {
				row.put(tx).await?;
				if prev.status == CandidateStatus::PendingJudgment
					&& candidate.status == CandidateStatus::Superseded
				{
					replaced = Some(row);
				}
			} else {
				row.add(tx).await?;
				if pending {
					replacement = Some(candidate);
				}
			}
		}
	}
	if let (Some(mut row), Some(next)) = (replaced, replacement)
		&& row.goal_revision == next.goal_revision.get()
		&& row.submitter_run_id == next.submitter_run_id.get()
	{
		row.superseded_by_id = Some(next.id.get());
		row.put(tx).await?;
	}
	for (index, attempt) in s.judgments.iter().enumerate() {
		let prior = old.and_then(|p| p.judgments.get(index));
		if prior == Some(attempt) {
			continue;
		}
		// Preserve the whole structured response, including a question or
		// reason, for an interrupted verdict adoption.
		let report = attempt.verdict.as_ref().map(to_value).transpose()?;
		let verdict = report
			.as_ref()
			.and_then(|v| v["verdict"].as_str())
			.map(str::to_owned);
		let row = JudgmentAttempts {
			id: attempt.id.get(),
			workspace_id: attempt.workspace_id.get(),
			task_id: attempt.task_id.get(),
			candidate_id: attempt.candidate_id.get(),
			goal_revision: attempt.goal_revision.get(),
			judge_run_id: attempt.judge_run_id.get(),
			attempt_number: number(attempt.number)?,
			dispatches: number(attempt.dispatches)?,
			verdict,
			defect_report: report,
			discarded: attempt.state == AttemptState::Discarded,
			created_at: attempt.started_at,
			finished_at: attempt.settled_at,
		};
		if prior.is_none() {
			row.add(tx).await?;
		} else {
			row.put(tx).await?;
		}
	}
	Ok(())
}
