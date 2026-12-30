//! ADR 0288: one submission at a time, judged by nobody who worked on it.
use crate::fixtures::*;
use aidash_domain::artifact::ArtifactRefusal;
use aidash_domain::budgets::{
	NewReservation, Purpose, Reservation, ReservationState, Reserved, Room,
};
use aidash_domain::candidate::{
	AfterAnswer, CandidateRefusal, CandidateStatus, CompletionCandidate, GapAnswer, Submission,
	Submitted, active, answer_gap, invalidate_former, submit,
};
use aidash_domain::judgment::{
	Affected, Applied, AttemptState, Defect, JudgmentAttempt, JudgmentRefusal, Verdict,
};
use aidash_domain::message::{BoardEntryKind, Message, board};
use aidash_domain::task::help::{Next, next_after_leaving};
use aidash_domain::task::{
	GoalChange, GoalText, Leave, MoreRoom, RunAuthority, RunKind, RunRefusal, Task, TaskLimits,
	TaskRefusal, TaskRun, TaskStatus,
};

const JUDGE: u128 = 0xF0;

fn met() -> Verdict {
	Verdict::Met {
		reason: "All 12 pages are summarized.".into(),
	}
}

/// A judge that a Worker executes, with the attempt it was started for.
fn judging(
	task: &mut Task,
	candidate: &CompletionCandidate,
	n: u128,
) -> (TaskRun, RunAuthority, JudgmentAttempt) {
	let (judge, authority) = working_as(task, JUDGE + n, RunKind::GoalJudge, at(0));
	let attempt =
		JudgmentAttempt::begin(id(0xE0 + n), task, candidate, &[], judge.id, at(0)).unwrap();
	(judge, authority, attempt)
}

/// Judge the pending submission with `verdict` and let it decide.
fn judged(
	task: &mut Task,
	candidates: &mut [CompletionCandidate],
	n: u128,
	verdict: Verdict,
) -> Applied {
	let candidate = active(task, candidates).unwrap().clone();
	let (judge, authority, mut attempt) = judging(task, &candidate, n);
	attempt
		.record(&judge, &authority, &candidate, verdict, at(1))
		.unwrap();
	attempt.apply(task, candidates, at(1)).unwrap()
}

/// Publish v4 and submit it, then publish v5 as a draft during the judgment. The Deliverable is
/// v4 and v5 stays a draft.
#[test]
fn draft_publish_during_judgment_leaves_submitted_version_intact() {
	let mut task = task();
	let (run, authority) = working(&task, 1, at(0));
	let v1 = publish(
		new_artifact(0x30, "v1"),
		None,
		&task,
		(&run, &authority),
		at(0),
	);
	let mut candidates = Vec::new();
	let submitted = submit(
		&task,
		&mut candidates,
		submission(0xC0, &task, "The summary", &[&v1]),
		&run,
		&authority,
		std::slice::from_ref(&v1),
		at(0),
	)
	.unwrap();
	assert_eq!(submitted, Submitted::Pending(id(0xC0)));

	let candidate = candidates[0].clone();
	let (judge, judges, mut attempt) = judging(&mut task, &candidate, 0);
	let v2 = publish(
		new_artifact(0x30, "v2"),
		Some(&v1),
		&task,
		(&run, &authority),
		at(1),
	);
	assert_eq!((v1.version, v2.version), (1, 2));
	attempt
		.record(&judge, &judges, &candidate, met(), at(1))
		.unwrap();
	assert_eq!(
		attempt.apply(&mut task, &mut candidates, at(1)).unwrap(),
		Applied::Completed
	);
	assert_eq!(task.status, TaskStatus::Completed);
	assert_eq!(task.deliverable_candidate_id, Some(id(0xC0)));
	assert_eq!(candidates[0].artifact_versions, [v1.reference()]);

	// New work stops with the Task.
	assert!(task.require_active().is_err());
	assert_eq!(
		attempt.apply(&mut task, &mut candidates, at(2)).unwrap(),
		Applied::Repeated
	);
}

/// Race two edits by the submitter. Exactly one takes the place of the submission it names;
/// another Agent's waits and cannot cancel the judgment.
#[test]
fn submitter_cas_race_and_other_agent_queued_submission() {
	let task = task();
	let (author, authors) = working(&task, 1, at(0));
	let (peer, peers) = working(&task, 2, at(0));
	let mut candidates = Vec::new();
	let mut hand_in = |new: Submission, by: (&TaskRun, &RunAuthority)| {
		submit(&task, &mut candidates, new, by.0, by.1, &[], at(0))
	};
	let answer = |n, text: &str, replaces| Submission {
		replaces,
		..submission(n, &task, text, &[])
	};
	let author = (&author, &authors);
	let peer = (&peer, &peers);
	hand_in(answer(0xC0, "v4", None), author).unwrap();
	assert_eq!(
		hand_in(answer(0xC1, "theirs", None), peer).unwrap(),
		Submitted::Queued(id(0xC1))
	);
	assert_eq!(
		refusal(hand_in(answer(0xC2, "theirs, better", Some(id(0xC0))), peer).unwrap_err()),
		CandidateRefusal::NotSubmitter { current: id(0xC0) }.into()
	);
	// Submitting the same thing again is the same submission, whoever does it.
	assert_eq!(
		hand_in(answer(0xC3, "v4", None), peer).unwrap(),
		Submitted::Same(id(0xC0))
	);

	assert_eq!(
		hand_in(answer(0xC4, "v5", Some(id(0xC0))), author).unwrap(),
		Submitted::Pending(id(0xC4))
	);
	assert_eq!(
		refusal(hand_in(answer(0xC5, "v5 too", Some(id(0xC0))), author).unwrap_err()),
		CandidateRefusal::Stale { current: id(0xC4) }.into()
	);
	let status = |n: u128| candidates.iter().find(|c| c.id == id(n)).unwrap().status;
	assert_eq!(status(0xC0), CandidateStatus::Superseded);
	assert_eq!(status(0xC4), CandidateStatus::PendingJudgment);
	assert_eq!(status(0xC1), CandidateStatus::Queued);
	assert_eq!(candidates.len(), 3);
}

/// An approved change of the Goal ends every former submission, queued ones too, and a late
/// verdict decides nothing. Discarded attempts count, and at the limit the Requester is asked.
#[test]
fn goal_revision_invalidation_and_finite_judgment_attempt_cap() {
	let (mut task, goal) = task_with(TaskLimits {
		max_judgment_attempts: 2,
		..TaskLimits::default()
	});
	let (mut run, authority) = working(&task, 1, at(0));
	let (mut peer, peers) = working(&task, 2, at(0));
	let mut candidates = Vec::new();
	for (n, by) in [(0xC0, (&run, &authority)), (0xC1, (&peer, &peers))] {
		let new = submission(n, &task, &format!("answer {n}"), &[]);
		submit(&task, &mut candidates, new, by.0, by.1, &[], at(0)).unwrap();
	}
	let candidate = candidates[0].clone();
	let (judge, judges, mut late) = judging(&mut task, &candidate, 0);
	late.record(&judge, &judges, &candidate, met(), at(1))
		.unwrap();

	let text = GoalText::parse("Summarize all 12 pages in Japanese.").unwrap();
	let GoalChange::Revised(revised) = task
		.revise_goal(&goal, requester(), goal.revision, text, at(1))
		.unwrap()
	else {
		panic!("the Goal changed")
	};
	assert_eq!(
		invalidate_former(&mut candidates, &revised),
		[id(0xC0), id(0xC1)]
	);
	assert_eq!(
		late.apply(&mut task, &mut candidates, at(1)).unwrap(),
		Applied::Discarded
	);
	assert_eq!(late.state, AttemptState::Discarded);
	assert_eq!(task.status, TaskStatus::Active);
	assert_eq!(task.started_judgment_attempts, 1);
	let stale = Submission {
		goal_revision: goal.revision,
		..submission(0xC2, &task, "old goal", &[])
	};
	assert!(submit(&task, &mut candidates, stale, &run, &authority, &[], at(1)).is_err());

	let new = submission(0xC3, &task, "Japanese", &[]);
	submit(&task, &mut candidates, new, &run, &authority, &[], at(1)).unwrap();
	let defects = Verdict::Defect {
		defects: vec![Defect {
			unmet_condition: "All 12 pages".into(),
			affected: Affected::Answer,
			reproduction: "Page 7 is not there.".into(),
			correction: "Add page 7.".into(),
		}],
	};
	assert!(matches!(
		judged(&mut task, &mut candidates, 1, defects),
		Applied::Defects { .. }
	));

	// The count survives a restart, and no third judgment begins.
	task = serde_json::from_value(serde_json::to_value(&task).unwrap()).unwrap();
	let new = submission(0xC4, &task, "Japanese, with page 7", &[]);
	submit(&task, &mut candidates, new, &run, &authority, &[], at(1)).unwrap();
	let pending = active(&task, &candidates).unwrap().clone();
	let refused =
		JudgmentAttempt::begin(id(0xE9), &mut task, &pending, &[], id(JUDGE), at(1)).unwrap_err();
	assert_eq!(
		refusal(refused),
		TaskRefusal::JudgmentLimit { attempts: 2 }.into()
	);
	retire(&mut run, &authority, at(1));
	retire(&mut peer, &peers, at(1));
	let room = Room {
		for_participants: true,
		for_judge: true,
	};
	assert_eq!(
		next_after_leaving(&task, &[run, peer], &candidates, false, room),
		Next::AskRequester
	);
	task.ask_requester(at(2)).unwrap();
	let one_more = MoreRoom {
		judgment_attempts: 1,
		review_rounds: 0,
	};
	task.go_on(requester(), one_more, at(3)).unwrap();
	let pending = active(&task, &candidates).unwrap().clone();
	assert!(JudgmentAttempt::begin(id(0xEA), &mut task, &pending, &[], id(JUDGE), at(3)).is_ok());
}

/// A person accepts a partial report. The Task stays incomplete until the judge finds the whole
/// Goal met, or the Requester changes the Goal.
#[test]
fn human_accepting_partial_report_cannot_complete_goal_q55() {
	let mut task = task();
	let (run, authority) = working(&task, 1, at(0));
	let mut candidates = Vec::new();
	let new = submission(0xC0, &task, "11 of 12 pages", &[]);
	submit(&task, &mut candidates, new, &run, &authority, &[], at(0)).unwrap();
	let asked = judged(
		&mut task,
		&mut candidates,
		0,
		Verdict::NeedsHuman {
			question: "Page 7 is locked. Can someone open it?".into(),
			reason: "The source could not be read.".into(),
		},
	);
	assert!(matches!(asked, Applied::AskHuman { .. }));

	for person in [requester(), owner()] {
		let accepts = GapAnswer::AcceptsAsIs("Good enough. I certify it as true.".into());
		assert_eq!(
			answer_gap(&task, &mut candidates, id(0xC0), person, &accepts).unwrap(),
			AfterAnswer::StillOpen
		);
		assert_eq!(candidates[0].status, CandidateStatus::NeedsHumanDecision);
		assert_eq!(task.status, TaskStatus::Active);
		assert_eq!(task.deliverable_candidate_id, None);
	}

	// A preference is evidence for the next judgment, which still examines everything.
	let prefers = GapAnswer::Preference("Leave page 7 out.".into());
	assert_eq!(
		answer_gap(&task, &mut candidates, id(0xC0), requester(), &prefers).unwrap(),
		AfterAnswer::JudgeAgain(Submitted::Pending(id(0xC0)))
	);
	assert_eq!(task.status, TaskStatus::Active);
	assert_eq!(
		judged(&mut task, &mut candidates, 1, met()),
		Applied::Completed
	);
	assert_eq!(task.started_judgment_attempts, 2);
}

/// A defect names the page and the version, so a peer can act on it, and names nobody to do so.
#[test]
fn a_defect_reaches_the_board_in_terms_a_peer_can_act_on() {
	let mut task = task();
	let (run, authority) = working(&task, 1, at(0));
	let report = publish(
		new_artifact(0x30, "report"),
		None,
		&task,
		(&run, &authority),
		at(0),
	);
	let mut candidates = Vec::new();
	let new = submission(0xC0, &task, "The report", &[&report]);
	let published = [report.clone()];
	submit(
		&task,
		&mut candidates,
		new,
		&run,
		&authority,
		&published,
		at(0),
	)
	.unwrap();
	let new = submission(0xC1, &task, "Another report", &[&report]);
	let (peer, peers) = working(&task, 2, at(0));
	submit(
		&task,
		&mut candidates,
		new,
		&peer,
		&peers,
		&published,
		at(0),
	)
	.unwrap();

	let defect = Defect {
		unmet_condition: "Every page is summarized.".into(),
		affected: Affected::Artifact {
			version: report.reference(),
			location: Some("page 7".into()),
		},
		reproduction: "Compare the headings with the 12 pages of book@1.".into(),
		correction: "Add the summary of page 7.".into(),
	};
	let applied = judged(
		&mut task,
		&mut candidates,
		0,
		Verdict::Defect {
			defects: vec![defect.clone()],
		},
	);
	// The next waiting submission moves up, because the Task still needs a result.
	assert_eq!(
		applied,
		Applied::Defects {
			defects: vec![defect.clone()],
			next: Some(id(0xC1))
		}
	);
	let message = Message::of_defect(id(0x40), &task, id(JUDGE), &defect, at(1));
	let entry = &board(&[message], &[], &published, at(1))[0];
	assert_eq!(entry.message.board_kind, Some(BoardEntryKind::JudgeDefect));
	assert_eq!(entry.artifacts[0].reference, report.reference());
	for part in ["page 7", "version 1", "To reproduce", "Correction"] {
		assert!(entry.message.body.contains(part), "{part}");
	}
}

/// Reject a stale verdict without losing costs or settling twice (ADR 0274, scenario 3).
///
/// Counting follows ADR 0288: the discarded attempt stays one started attempt. It is neither
/// given back nor counted again.
#[test]
fn scenario_03_pending_output_provisional_changed_target_invalidates_and_no_double_billing() {
	let mut task = task();
	let (run, authority) = working(&task, 1, at(0));
	let mut candidates = Vec::new();

	// 1. While a version is still being published there is nothing to judge, and nothing is
	// counted or charged.
	let report = publish(
		new_artifact(0x30, "report"),
		None,
		&task,
		(&run, &authority),
		at(0),
	);
	let new = || submission(0xC0, &task, "The report", &[&report]);
	let unpublished = submit(&task, &mut candidates, new(), &run, &authority, &[], at(0));
	assert_eq!(
		refusal(unpublished.unwrap_err()),
		ArtifactRefusal::NotFound.into()
	);
	assert_eq!((candidates.len(), task.started_judgment_attempts), (0, 0));

	// 2. Once it is there, one call is paid for and its verdict is stored.
	let published = [report.clone()];
	submit(
		&task,
		&mut candidates,
		new(),
		&run,
		&authority,
		&published,
		at(0),
	)
	.unwrap();
	let candidate = candidates[0].clone();
	let (judge, judges, mut attempt) = judging(&mut task, &candidate, 0);
	let paid_call = || NewReservation {
		attempt_id: id(0x90),
		tenant_id: shared_tenant().id,
		authority: judges,
		purpose: Purpose::GoalJudge,
		request_digest: "sha256:judge".into(),
		estimate_nanocredits: 100,
	};
	let reserve = |existing: Option<&Reservation>| {
		Reservation::take(existing, paid_call(), &UNLIMITED, at(0)).unwrap()
	};
	let Reserved::Fresh(mut charge) = reserve(None) else {
		panic!("the first reservation is fresh")
	};
	attempt.begin_dispatch(&judge, &judges, at(0)).unwrap();
	attempt
		.record(&judge, &judges, &candidate, met(), at(1))
		.unwrap();
	assert!(charge.settle(80, at(1)).unwrap());

	// 3. The transaction that applies it fails. Recovery finds the verdict and the charge, and
	// makes no second call.
	let recovered: JudgmentAttempt =
		serde_json::from_value(serde_json::to_value(&attempt).unwrap()).unwrap();
	assert_eq!(recovered.state, AttemptState::VerdictRecorded);
	assert_eq!(
		reserve(Some(&charge)),
		Reserved::Recovered(ReservationState::Completed)
	);
	assert!(!charge.settle(80, at(2)).unwrap());
	let mut again = recovered.clone();
	assert!(again.begin_dispatch(&judge, &judges, at(1)).is_err());
	let (mut done, mut same_candidates) = (task.clone(), candidates.clone());
	assert_eq!(
		again.apply(&mut done, &mut same_candidates, at(1)).unwrap(),
		Applied::Completed
	);

	// 4. Had the submitter replaced its work first, the paid verdict would decide nothing. Its
	// cost and its count stay.
	let v2 = publish(
		new_artifact(0x30, "report v2"),
		Some(&report),
		&task,
		(&run, &authority),
		at(1),
	);
	let replacement = Submission {
		replaces: Some(id(0xC0)),
		..submission(0xC1, &task, "The report", &[&v2])
	};
	let published = [report, v2];
	submit(
		&task,
		&mut candidates,
		replacement,
		&run,
		&authority,
		&published,
		at(1),
	)
	.unwrap();
	let mut late = recovered;
	assert_eq!(
		late.apply(&mut task, &mut candidates, at(1)).unwrap(),
		Applied::Discarded
	);
	assert_eq!(charge.counts(), (80, 0));
	assert_eq!(task.started_judgment_attempts, 1);
	assert_eq!(task.status, TaskStatus::Active);
	assert_eq!(active(&task, &candidates).unwrap().id, id(0xC1));
}

/// One judge at a time holds the judgment, by its Run's lease: a restart keeps generation and
/// deadline, an expired one is taken over, and the former holder's late verdict is refused.
#[test]
fn judgment_reservation_survives_replay_and_fences_a_late_verdict() {
	let reload = |run: &TaskRun| -> TaskRun {
		serde_json::from_value(serde_json::to_value(run).unwrap()).unwrap()
	};
	let mut task = task();
	let (run, authority) = working(&task, 1, at(0));
	let mut candidates = Vec::new();
	let new = submission(0xC0, &task, "The report", &[]);
	submit(&task, &mut candidates, new, &run, &authority, &[], at(0)).unwrap();
	let candidate = candidates[0].clone();
	let (judge, first, mut attempt) = judging(&mut task, &candidate, 0);

	let mut judge = reload(&judge);
	assert_eq!(judge.execution_generation.get(), 1);
	let expires = judge.lease_expires_at.unwrap();
	assert_eq!(expires, at(0) + LEASE);
	// Nobody else judges the same submission meanwhile, and none is counted.
	assert!(judge.acquire("worker-2", LEASE, at(1)).is_err());
	let second_attempt = JudgmentAttempt::begin(
		id(0xE9),
		&mut task,
		&candidate,
		std::slice::from_ref(&attempt),
		id(JUDGE + 9),
		at(1),
	);
	assert_eq!(
		refusal(second_attempt.unwrap_err()),
		JudgmentRefusal::Underway {
			judgment: attempt.id
		}
		.into()
	);

	let second = judge.acquire("worker-2", LEASE, expires).unwrap();
	assert_eq!(second.generation.get(), 2);
	assert!(
		attempt
			.record(&judge, &first, &candidate, met(), expires)
			.is_err()
	);
	attempt
		.record(&judge, &second, &candidate, met(), expires)
		.unwrap();

	// Applying it twice is applying it once.
	assert_eq!(
		attempt.apply(&mut task, &mut candidates, expires).unwrap(),
		Applied::Completed
	);
	assert_eq!(
		attempt.apply(&mut task, &mut candidates, expires).unwrap(),
		Applied::Repeated
	);
	judge.leave(&second, Leave::Done, expires).unwrap();
	assert_eq!(judge.lease_expires_at, None);
	assert_eq!(task.started_judgment_attempts, 1);
}

#[test]
fn a_participant_is_no_judge_and_a_judge_submits_nothing() {
	let mut task = task();
	let (run, authority) = working(&task, 1, at(0));
	let mut candidates = Vec::new();
	let new = submission(0xC0, &task, "The report", &[]);
	submit(&task, &mut candidates, new, &run, &authority, &[], at(0)).unwrap();
	let candidate = candidates[0].clone();
	let mut attempt =
		JudgmentAttempt::begin(id(0xE0), &mut task, &candidate, &[], run.id, at(0)).unwrap();
	assert_eq!(
		refusal(
			attempt
				.record(&run, &authority, &candidate, met(), at(1))
				.unwrap_err()
		),
		JudgmentRefusal::NotItsJudge.into()
	);
	let (judge, judges) = working_as(&task, JUDGE, RunKind::GoalJudge, at(0));
	let new = submission(0xC1, &task, "My own version", &[]);
	assert_eq!(
		refusal(submit(&task, &mut candidates, new, &judge, &judges, &[], at(0)).unwrap_err()),
		RunRefusal::NotAParticipant.into()
	);
}

#[test]
fn judgment_rejects_a_candidate_or_judge_outside_the_task() {
	let mut task = task();
	let (peer, authority) = working(&task, 1, at(0));
	let mut candidates = Vec::new();
	submit(
		&task,
		&mut candidates,
		submission(0xAC, &task, "Done", &[]),
		&peer,
		&authority,
		&[],
		at(0),
	)
	.unwrap();
	let candidate = active(&task, &candidates).unwrap();
	let mut other = candidate.clone();
	other.workspace_id = id(0xfe);
	assert!(active(&task, std::slice::from_ref(&other)).is_none());
	assert!(JudgmentAttempt::begin(id(0xE1), &mut task, &other, &[], id(JUDGE), at(0)).is_err());
	let (judge, _, mut attempt) = judging(&mut task, candidate, 2);
	let mut foreign = task.clone();
	foreign.id = id(0xFF);
	let (run, authority) = working_as(
		&foreign,
		judge.id.get().as_u128(),
		RunKind::GoalJudge,
		at(0),
	);
	assert!(attempt.begin_dispatch(&run, &authority, at(1)).is_err());
	assert_eq!(attempt.dispatches, 0);
}
