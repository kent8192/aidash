//! What a Task makes of work that is taken back, sent back or asked about, and
//! which changes it refuses without a trace.
use super::*;
use aidash_domain::{
	judgment::{Affected, Defect},
	message::Author,
	task::{GoalChange, help::HelpStatus},
};

fn report() -> NewArtifact {
	NewArtifact {
		id: Uuid::new_v4().into(),
		name: "report.txt".into(),
		sha256: "a".repeat(64),
		size_bytes: 12,
		storage_key: "report/1".into(),
		media_type: "text/plain".into(),
		input_version: None,
		completed_range: None,
		files_manifest: None,
	}
}
fn says(body: &str, artifact_refs: Vec<ArtifactVersionRef>) -> NewMessage {
	NewMessage {
		id: Uuid::new_v4().into(),
		reply_to: None,
		board_kind: Some(BoardEntryKind::Announcement),
		body: body.into(),
		artifact_refs,
	}
}
fn statuses(ws: &WorkspaceState, task: TaskId) -> Vec<CandidateStatus> {
	let candidates = &ws.tasks[&task].candidates;
	candidates.iter().map(|c| c.status).collect()
}

/// A withdrawn version ends the judgment of what was submitted with it, so the
/// next submission has its turn, and nobody can bring the version back.
#[test]
fn a_withdrawn_version_ends_its_judgment_and_leaves_the_board() {
	let (mut ws, runs) = participants(2, NOW);
	let (author, peer) = (runs[0], runs[1]);
	let (task, person) = (author.task_id, ws.tenant.owner_identity_id);
	let version = ws.publish(author, report(), None, NOW).unwrap().reference();
	ws.post_run(author, says("Here it is", vec![version]), NOW)
		.unwrap();
	let first = Submission {
		artifact_versions: vec![version],
		..submit("Page 3 is missing")
	};
	let next = submit("Nothing is missing");
	ws.submit(author, first.clone(), NOW).unwrap();
	assert_eq!(
		ws.submit(peer, next.clone(), NOW).unwrap(),
		Submitted::Queued(next.id)
	);
	let judging = judge(&mut ws, task);
	let shown = |ws: &WorkspaceState| {
		let board = ws.board(person, task, NOW).unwrap();
		let entry = board.iter().find(|e| e.message.body == "Here it is");
		entry.unwrap().artifacts.len()
	};
	assert_eq!(shown(&ws), 1);

	let unknown = ArtifactVersionRef {
		version: 9,
		..version
	};
	assert!(matches!(
		ws.withdraw_artifact(task, person, unknown, NOW),
		Err(Error::NotFound(_))
	));
	ws.withdraw_artifact(task, person, version, NOW).unwrap();
	assert_eq!(
		statuses(&ws, task),
		[
			CandidateStatus::Superseded,
			CandidateStatus::PendingJudgment
		]
	);
	let judgments = &ws.tasks[&task].judgments;
	assert_eq!(judgments[0].state, AttemptState::Discarded);
	assert_eq!(judgments[1].candidate_id, next.id);
	assert!(ws.verdict(judging, accepted(), NOW).is_err());
	assert_eq!(shown(&ws), 0);

	let again = Submission {
		id: Uuid::new_v4().into(),
		..first.clone()
	};
	assert!(matches!(
		ws.submit(author, again, NOW),
		Err(Error::NotFound(_))
	));
	assert!(matches!(
		ws.post_run(author, says("Again", vec![version]), NOW),
		Err(Error::NotFound(_))
	));
	// An id names one submission, whatever became of it.
	for id in [first.id, next.id] {
		let reused = Submission {
			id,
			..submit("Something else")
		};
		assert!(matches!(
			ws.submit(author, reused, NOW),
			Err(Error::Conflict(_))
		));
	}
	assert_eq!(ws.tasks[&task].candidates.len(), 2);
}

/// Each defect is on the Board for the participants, who go on, while the
/// submission that waited is judged next.
#[test]
fn defects_are_posted_and_the_next_submission_is_judged() {
	let (mut ws, runs) = participants(1, NOW);
	let author = runs[0];
	let (task, person) = (author.task_id, ws.tenant.owner_identity_id);
	let version = ws.publish(author, report(), None, NOW).unwrap().reference();
	let first = Submission {
		artifact_versions: vec![version],
		..submit("Page 3 is missing")
	};
	let next = submit("Pages 3 and 4 are missing");
	ws.submit(author, first, NOW).unwrap();
	ws.submit(author, next.clone(), NOW).unwrap();
	let judge = judge(&mut ws, task);
	let defect = |affected| Defect {
		unmet_condition: "All missing pages are listed.".into(),
		affected,
		reproduction: "Open the report.".into(),
		correction: "List page 4 too.".into(),
	};
	let elsewhere = Affected::Artifact {
		version: ArtifactVersionRef {
			version: 2,
			..version
		},
		location: None,
	};
	let unrelated = Verdict::Defect {
		defects: vec![defect(elsewhere)],
	};
	assert!(ws.verdict(judge, unrelated, NOW).is_err());
	let defects = vec![
		defect(Affected::Answer),
		defect(Affected::Artifact {
			version,
			location: Some("page 4".into()),
		}),
	];
	let verdict = Verdict::Defect {
		defects: defects.clone(),
	};
	assert_eq!(
		ws.verdict(judge, verdict, NOW).unwrap(),
		Applied::Defects {
			defects,
			next: Some(next.id)
		}
	);
	let board = ws.board(person, task, NOW).unwrap();
	let mut posted: Vec<_> = board
		.iter()
		.filter(|e| e.message.board_kind == Some(BoardEntryKind::JudgeDefect))
		.map(|e| {
			assert_eq!(e.message.author, Author::Run(judge.run_id));
			assert!(e.message.body.contains("List page 4 too."));
			e.message.artifact_refs.clone()
		})
		.collect();
	posted.sort();
	assert_eq!(posted, [vec![], vec![version]]);
	assert_eq!(
		statuses(&ws, task),
		[
			CandidateStatus::DefectReported,
			CandidateStatus::PendingJudgment
		]
	);
	let state = &ws.tasks[&task];
	assert_eq!(state.task.status, TaskStatus::Active);
	assert_eq!(state.judgments.last().unwrap().candidate_id, next.id);
	assert!(ws.admit(author, NOW).is_ok());
}

/// A question about one submission does not hold up the others: the Task goes
/// on, and the answer puts the submission back in the queue.
#[test]
fn a_question_does_not_hold_up_the_next_submission() {
	let (mut ws, runs) = participants(1, NOW);
	let author = runs[0];
	let (task, person) = (author.task_id, ws.tenant.owner_identity_id);
	let (first, next) = (submit("The first edition"), submit("Both editions"));
	ws.submit(author, first.clone(), NOW).unwrap();
	ws.submit(author, next.clone(), NOW).unwrap();
	let judge = judge(&mut ws, task);
	let verdict = Verdict::NeedsHuman {
		question: "Which edition?".into(),
		reason: "The Goal names none.".into(),
	};
	assert_eq!(
		ws.verdict(judge, verdict, NOW).unwrap(),
		Applied::AskHuman {
			question: "Which edition?".into(),
			next: Some(next.id)
		}
	);
	let state = &ws.tasks[&task];
	assert_eq!(state.task.status, TaskStatus::Active);
	assert_eq!(state.judgments.last().unwrap().candidate_id, next.id);
	let asked = state.messages.last().unwrap();
	assert_eq!(asked.board_kind, Some(BoardEntryKind::Question));
	assert_eq!(asked.body, "Which edition?");
	assert!(ws.admit(author, NOW).is_ok());

	let answer = GapAnswer::Information("The second".into());
	assert_eq!(
		ws.answer_gap(task, person, first.id, answer, NOW).unwrap(),
		AfterAnswer::JudgeAgain(Submitted::Queued(first.id))
	);
	assert_eq!(
		statuses(&ws, task),
		[CandidateStatus::Queued, CandidateStatus::PendingJudgment]
	);
}

/// Help that waited for a Slot joins with the next free Worker, unless the Goal
/// it was asked for has changed or nobody may work for the Requester any more.
#[test]
fn waiting_help_joins_with_a_free_worker_or_not_at_all() {
	let (mut ws, runs) = participants(1, NOW);
	let asking = runs[0];
	let (task, person) = (asking.task_id, ws.tenant.owner_identity_id);
	let agent = ws.tasks[&task].agents[0].clone();
	assert_eq!(
		ws.request_help(asking, agent.clone(), "Check the index", 0, NOW)
			.unwrap(),
		Admission::WaitsForSlot
	);
	assert_eq!(ws.actionable_units(NOW).unwrap().ready_runs, 1);
	let minute = Duration::minutes(1);

	let mut revised = ws.clone();
	let goal = GoalText::parse("List the torn pages").unwrap();
	assert!(matches!(
		revised
			.revise_goal(task, person, GoalRevision::FIRST, goal, NOW)
			.unwrap(),
		GoalChange::Revised(_)
	));
	assert_eq!(revised.tasks[&task].help[0].status, HelpStatus::Dropped);
	assert_eq!(revised.acquire_next("free", minute, NOW).unwrap(), None);

	let mut left = ws.clone();
	Arc::make_mut(&mut left.tenant_members).remove(&person);
	assert_eq!(demand(&left, NOW).demand_slots, 0);
	assert_eq!(left.acquire_next("free", minute, NOW).unwrap(), None);

	let joined = ws.acquire_next("free", minute, NOW).unwrap().unwrap();
	assert_ne!(joined.run_id, asking.run_id);
	let state = &ws.tasks[&task];
	assert_eq!(state.help[0].status, HelpStatus::Admitted);
	assert_eq!(state.help[0].admitted_run_id, Some(joined.run_id));
	assert_eq!(state.runs[&joined.run_id].agent(), agent);
	assert!(ws.participant(joined, NOW).is_ok());
}

/// The Task lets one Run execute at a time, and a lease is only ever extended.
#[test]
fn a_slot_and_a_lease_are_not_given_twice() {
	let (mut ws, runs) = participants(2, NOW);
	let (busy, waiting) = (runs[0], runs[1]);
	let task = busy.task_id;
	ws.task_mut(task).unwrap().task.max_concurrency = 1;
	ws.leave(waiting, Leave::Yield, NOW).unwrap();
	let hour = Duration::hours(1);
	assert!(matches!(
		ws.acquire(task, waiting.run_id, "worker", hour, NOW),
		Err(Error::Conflict(_))
	));
	let lease = ws.tasks[&task].runs[&busy.run_id].lease_expires_at;
	assert!(matches!(
		ws.heartbeat(busy, Duration::zero(), NOW),
		Err(Error::Invalid(_))
	));
	assert_eq!(ws.tasks[&task].runs[&busy.run_id].lease_expires_at, lease);
	// Its Worker is gone: there is nobody to warn, and another may take it over.
	let lost = lease.unwrap();
	assert_eq!(
		ws.detect_stall(task, busy.run_id, lost).unwrap(),
		Stall::None
	);
	assert_eq!(ws.tasks[&task].runs[&busy.run_id].stall_warned_at, None);
	ws.acquire(task, waiting.run_id, "worker", hour, lost)
		.unwrap();
}

#[test]
fn a_task_starts_once_and_is_delivered_only_after_it_ended() {
	let (mut ws, runs) = participants(1, NOW);
	let task = runs[0].task_id;
	let agents = ws.tasks[&task].agents.clone();
	let new = task_of(&ws, ws.tenant.owner_identity_id);
	let from_event = NewTask {
		duty_event_id: Some(Uuid::new_v4().into()),
		..new.clone()
	};
	assert!(matches!(
		ws.start_task(from_event, &agents, NOW),
		Err(Error::Invalid(_))
	));
	ws.start_task(new.clone(), &agents, NOW).unwrap();
	assert!(matches!(
		ws.start_task(new, &agents, NOW),
		Err(Error::Conflict(_))
	));
	assert_eq!(ws.tasks.len(), 2);
	assert!(matches!(
		ws.task_mut(task).unwrap().mark_delivered(NOW),
		Err(Error::Conflict(_))
	));
	assert_eq!(ws.tasks[&task].delivered_at, None);
}

/// A refused request of a Run leaves it at work.
#[test]
fn a_run_goes_on_after_a_request_that_makes_no_sense() {
	let (mut ws, runs) = participants(1, NOW);
	let auth = runs[0];
	let (task, person) = (auth.task_id, ws.tenant.owner_identity_id);
	assert!(matches!(
		ws.wait_operation(auth, "  ".into(), NOW),
		Err(Error::Invalid(_))
	));
	assert!(matches!(
		ws.answer_run(task, auth.run_id, person, json!("yes"), NOW),
		Err(Error::Conflict(_))
	));
	let stranger = AgentRef {
		agent_id: "stranger".into(),
		agent_version: "1.0.0".into(),
	};
	assert!(
		ws.request_help(auth, stranger, "Check the index", 1, NOW)
			.unwrap_err()
			.is_forbidden()
	);
	let taken = NewSpecialist {
		agent: ws.tasks[&task].agents[0].clone(),
		name: "Reader".into(),
		instructions: "Check the index".into(),
		engine: ws.engine(&ws.tasks[&task].runs[&auth.run_id]).unwrap(),
		uses: WorkingSet::default(),
	};
	assert!(matches!(
		ws.create_specialist(auth, taken, NOW),
		Err(Error::Conflict(_))
	));
	let message = says("Investigating", Vec::new());
	ws.post_run(auth, message.clone(), NOW).unwrap();
	assert!(matches!(
		ws.post_run(auth, message, NOW),
		Err(Error::Conflict(_))
	));
	let state = &ws.tasks[&task];
	assert_eq!(state.messages.len(), 1);
	assert!(state.help.is_empty() && state.specialists.is_empty());
	assert_eq!(state.runs[&auth.run_id].phase, RunPhase::Running);
}

/// A call is paid for by the route it was first reserved for.
#[test]
fn an_attempt_keeps_its_model() {
	let (mut ws, runs) = participants(1, NOW);
	let new = NewReservation {
		payment: Payment::Included,
		..charge(&ws, runs[0], Purpose::Participant)
	};
	let route = |model: &str| InferenceRoute {
		model: model.into(),
		connection_id: None,
	};
	assert!(matches!(
		ws.reserve_inference(new.clone(), route(" "), NOW),
		Err(Error::Invalid(_))
	));
	assert!(ws.reservations.is_empty());
	ws.reserve_inference(new.clone(), route("primary"), NOW)
		.unwrap();
	assert!(matches!(
		ws.reserve_inference(new.clone(), route("other"), NOW),
		Err(Error::Conflict(_))
	));
	assert!(matches!(
		ws.reserve_inference(new, route("primary"), NOW).unwrap(),
		Reserved::Recovered(ReservationState::Dispatched)
	));
	assert_eq!(ws.reservations.len(), 1);
}
