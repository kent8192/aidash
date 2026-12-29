use super::*;
use crate::{
	OutsideTx,
	ports::WorkspaceRepository,
	test_support::{MemoryRepository, participants},
};
use aidash_domain::{
	BoardEntryKind, CandidateStatus, RunPhase,
	artifact::NewArtifact,
	budgets::{NewReservation, Purpose, ReservationState, Reserved},
	candidate::{AfterAnswer, GapAnswer, Submission, Submitted},
	ids::GoalRevision,
	judgment::{Applied, AttemptState, Verdict},
	message::NewMessage,
	notice::NoticeKind,
	scaling::SlotFacts,
	task::{GoalText, Leave, Stall, TaskLimits, help::Admission, specialist::NewSpecialist},
};
use chrono::Duration;
use serde_json::json;

const NOW: DateTime<Utc> = DateTime::UNIX_EPOCH;

fn submit(answer: &str) -> Submission {
	Submission {
		id: Uuid::new_v4().into(),
		goal_revision: GoalRevision::FIRST,
		answer_text: answer.into(),
		artifact_versions: Vec::new(),
		replaces: None,
	}
}
fn judge(ws: &mut WorkspaceState, task: TaskId) -> RunAuthority {
	let judge = ws.tasks[&task].judgments.last().unwrap().judge_run_id;
	ws.acquire(task, judge, "judge", Duration::hours(1), NOW)
		.unwrap()
}
fn accepted() -> Verdict {
	Verdict::Met {
		reason: "Checked all pages.".into(),
	}
}
fn charge(authority: RunAuthority, purpose: Purpose, amount: i64) -> NewReservation {
	NewReservation {
		attempt_id: Uuid::new_v4().into(),
		authority,
		purpose,
		request_digest: "b".repeat(64),
		estimate_nanocredits: amount,
	}
}

#[test]
fn a_peer_finishes_with_the_retired_authors_exact_version() {
	let (mut ws, runs) = participants(2, NOW);
	let (author, peer) = (runs[0], runs[1]);
	let id = author.task_id;
	let artifact = Uuid::new_v4().into();
	let report = |version| NewArtifact {
		id: artifact,
		name: "report.txt".into(),
		sha256: format!("{version:064x}"),
		size_bytes: 12,
		storage_key: format!("report/{version}"),
		media_type: "text/plain".into(),
		input_version: None,
		completed_range: None,
		files_manifest: None,
	};
	let first = ws.publish(author, report(1), None, NOW).unwrap();
	let paid = charge(author, Purpose::Work, 10);
	let route = InferenceRoute {
		model: "primary".into(),
		connection_id: None,
	};
	ws.reserve_inference(paid.clone(), route.clone(), NOW)
		.unwrap();
	let mut result = submit("Page 3 is missing");
	result.artifact_versions.push(first.reference());
	let proposed = ws.submit(peer, result.clone(), NOW).unwrap();
	assert_eq!(proposed, Submitted::Pending(result.id));
	result.id = Uuid::new_v4().into();
	assert!(matches!(
		ws.submit(author, result, NOW).unwrap(),
		Submitted::Same(_)
	));
	let judge = judge(&mut ws, id);
	assert!(ws.publish(judge, report(2), None, NOW).is_err());
	let second = ws.publish(author, report(2), None, NOW).unwrap();
	assert_eq!(second.version, 2);
	ws.leave(author, Leave::Retire, NOW).unwrap();
	ws.leave(peer, Leave::Retire, NOW).unwrap();
	assert_eq!(ws.tasks[&id].task.all_retired_review_rounds, 0);
	assert_eq!(
		ws.verdict(judge, accepted(), NOW).unwrap(),
		Applied::Completed
	);
	let state = ws.task_mut(id).unwrap();
	assert_eq!(
		state
			.outcome()
			.unwrap()
			.deliverable
			.unwrap()
			.artifact_versions,
		vec![first.reference()]
	);
	assert!(state.mark_delivered(NOW).unwrap());
	assert!(!state.mark_delivered(NOW).unwrap());
	assert!(state.outcome().is_none());
	use aidash_domain::provider::usage::{ProviderCost, ReportedUsage};
	assert_eq!(
		ws.reconcile_stale_dispatches(NOW).unwrap(),
		vec![paid.attempt_id]
	);
	assert!(ws.reconcile_stale_dispatches(NOW).unwrap().is_empty());
	assert_eq!(ws.allowance(NOW).reserved_nanocredits, 10);
	let report = ReportedUsage {
		input_tokens: Some(13),
		cache_read_tokens: Some(8),
		..Default::default()
	};
	assert!(!ws.record_usage(paid.attempt_id, report, NOW).unwrap());
	let late = |n| ReportedUsage {
		output_tokens: Some(n),
		cost: Some(ProviderCost {
			nanocredits: 7,
			upstream_nanocredits: None,
		}),
		..Default::default()
	};
	assert!(ws.record_usage(paid.attempt_id, late(4), NOW).unwrap());
	assert!(!ws.record_usage(paid.attempt_id, late(9), NOW).unwrap());
	let saved = &ws.inference_usage[&paid.attempt_id];
	assert_eq!(saved.route, route);
	assert_eq!(
		(
			saved.input_tokens,
			saved.cache_read_tokens,
			saved.output_tokens
		),
		(Some(13), Some(8), Some(4))
	);
	assert_eq!(ws.allowance(NOW).spent_nanocredits, 7);
	assert_eq!(ws.reservations[&paid.attempt_id].run_id, author.run_id);
}

#[tokio::test]
async fn only_one_submitter_edit_commits_and_a_goal_revision_invalidates_the_queue() {
	let (mut ws, runs) = participants(2, NOW);
	let (author, peer) = (runs[0], runs[1]);
	let id = author.task_id;
	let first = submit("draft");
	let pending = first.id;
	ws.submit(author, first, NOW).unwrap();
	let old = judge(&mut ws, id);
	let replacement = |words: &str| Submission {
		replaces: Some(pending),
		..submit(words)
	};
	assert!(ws.submit(peer, replacement("unauthorized"), NOW).is_err());
	let queued = submit("alternative");
	assert_eq!(
		ws.submit(peer, queued.clone(), NOW).unwrap(),
		Submitted::Queued(queued.id)
	);
	let workspace = ws.workspace.id;
	let repo = MemoryRepository::new(ws);
	let edit = async |answer: &str| {
		let new = replacement(answer);
		OutsideTx::test_root(async |out| {
			repo.transact(out, workspace, move |state, now| {
				state.submit(author, new, now)
			})
			.await
		})
		.await
	};
	let (a, b) = tokio::join!(edit("one"), edit("two"));
	let winner = match (a, b) {
		(
			Ok(Submitted::Pending(w)),
			Err(Error::StaleCandidate {
				current: Some(c), ..
			}),
		)
		| (
			Err(Error::StaleCandidate {
				current: Some(c), ..
			}),
			Ok(Submitted::Pending(w)),
		) => {
			assert_eq!(c, w);
			w
		}
		other => panic!("{other:?}"),
	};
	let mut ws = repo.snapshot();
	assert!(ws.verdict(old, accepted(), NOW).is_err());
	assert_eq!(ws.tasks[&id].judgments[0].state, AttemptState::Discarded);
	assert_eq!(ws.tasks[&id].judgments[1].candidate_id, winner);
	let now = NOW + Duration::seconds(1);
	let goal = GoalText::parse("Report every page").unwrap();
	assert!(
		ws.revise_goal(
			id,
			Uuid::new_v4().into(),
			GoalRevision::FIRST,
			goal.clone(),
			now
		)
		.is_err()
	);
	ws.revise_goal(
		id,
		ws.workspace.owner_identity_id,
		GoalRevision::FIRST,
		goal,
		now,
	)
	.unwrap();
	let t = &ws.tasks[&id];
	assert!(
		t.candidates
			.iter()
			.all(|c| c.status == CandidateStatus::Superseded)
	);
	assert_eq!(t.task.started_judgment_attempts, 2);
	assert_eq!(t.goals.len(), 2);
	assert_eq!(t.task.status, TaskStatus::Active);
}

#[test]
fn human_partial_acceptance_and_a_retry_cannot_bypass_the_judge_limit() {
	let (mut ws, runs) = participants(1, NOW);
	let worker = runs[0];
	let task = worker.task_id;
	let who = ws.workspace.owner_identity_id;
	ws.task_mut(task).unwrap().task.max_judgment_attempts = 1;
	let new = submit("Only the first half");
	let id = new.id;
	ws.submit(worker, new, NOW).unwrap();
	let auth = judge(&mut ws, task);
	let call = charge(auth, Purpose::Judgment, 8);
	ws.reserve(call.clone(), NOW).unwrap();
	ws.release_unsent(call.attempt_id, NOW).unwrap();
	let second = charge(auth, Purpose::Judgment, 8);
	ws.reserve(second.clone(), NOW).unwrap();
	assert!(matches!(
		ws.reserve(second.clone(), NOW).unwrap(),
		Reserved::Recovered(ReservationState::Dispatched)
	));
	ws.settle(second.attempt_id, 6, NOW).unwrap();
	let question = Verdict::NeedsHuman {
		question: "Which edition?".into(),
		reason: "Only one edition is accessible.".into(),
	};
	ws.verdict(auth, question, NOW).unwrap();
	assert_eq!(
		ws.answer_gap(
			task,
			who,
			id,
			GapAnswer::AcceptsAsIs("Good enough".into()),
			NOW
		)
		.unwrap(),
		AfterAnswer::StillOpen
	);
	ws.answer_gap(
		task,
		who,
		id,
		GapAnswer::Information("Second edition".into()),
		NOW,
	)
	.unwrap();
	let state = &ws.tasks[&task];
	assert_eq!(state.task.status, TaskStatus::WaitingForHuman);
	assert_eq!(state.task.started_judgment_attempts, 1);
	assert_eq!(state.judgments[0].dispatches, 2);
	assert_eq!(
		state.clarifications(id).unwrap(),
		vec![(
			"Which edition?".into(),
			GapAnswer::Information("Second edition".into())
		)]
	);
	assert!(state.runs.values().all(|r| r.phase != RunPhase::Running));
	assert!(state.task.deliverable_candidate_id.is_none());
}

#[test]
fn help_coalesces_and_a_specialist_shares_access_and_judgment_headroom() {
	let (mut ws, runs) = participants(2, NOW);
	let (a, b) = (runs[0], runs[1]);
	let id = a.task_id;
	let t = ws.task_mut(id).unwrap();
	t.task.budget_limit_nanocredits = Some(30);
	t.task.judge_headroom_nanocredits = 10;
	t.task.max_concurrency = 3;
	let agent = AgentRef {
		agent_id: "reader-specialist".into(),
		agent_version: "1".into(),
	};
	let mut proposed = NewSpecialist {
		agent: agent.clone(),
		name: "Reader".into(),
		instructions: "Check the index".into(),
		uses: WorkingSet::default(),
	};
	proposed.uses.connections.insert(Uuid::new_v4().into());
	assert!(ws.create_specialist(a, proposed.clone(), NOW).is_err());
	proposed.uses.connections.clear();
	ws.create_specialist(a, proposed, NOW).unwrap();
	assert_eq!(
		ws.request_help(a, agent.clone(), " Check index", 0, NOW)
			.unwrap(),
		Admission::WaitsForSlot
	);
	assert_eq!(ws.actionable_units(NOW).unwrap().ready_runs, 1);
	let Admission::Joined(joined) = ws
		.request_help(b, agent.clone(), "check  INDEX", 1, NOW)
		.unwrap()
	else {
		panic!()
	};
	assert!(joined.is_task_local_specialist);
	assert_eq!(ws.tasks[&id].help[0].requested_by, vec![a.run_id, b.run_id]);
	assert!(ws.request_help(a, agent, "other request", 1, NOW).is_err());
	let specialist = ws
		.acquire(id, joined.id, "free", Duration::minutes(1), NOW)
		.unwrap();
	ws.submit(a, submit("draft"), NOW).unwrap();
	ws.leave(a, Leave::Retire, NOW).unwrap();
	let judge = judge(&mut ws, id);
	ws.reserve(charge(specialist, Purpose::Work, 20), NOW)
		.unwrap();
	assert!(matches!(
		ws.reserve(charge(b, Purpose::Work, 1), NOW),
		Err(Error::BudgetExhausted { .. })
	));
	ws.reserve(charge(judge, Purpose::Judgment, 10), NOW)
		.unwrap();
	assert_eq!(ws.allowance(NOW).reserved_nanocredits, 30);
}

#[test]
fn warnings_precede_reclamation_and_reviews_end_in_a_question() {
	let (mut ws, runs) = participants(1, NOW);
	let auth = runs[0];
	let task = auth.task_id;
	ws.task_mut(task)
		.unwrap()
		.task
		.max_all_retired_review_rounds = 1;
	let warn = NOW + Duration::minutes(15);
	assert_eq!(
		ws.detect_stall(task, auth.run_id, warn).unwrap(),
		Stall::Warn
	);
	let notice = ws.turn(auth, warn).unwrap().unwrap();
	assert!(matches!(
		notice.notices[0].kind,
		NoticeKind::StallWarning { .. }
	));
	let now = warn + Duration::minutes(10);
	assert_eq!(
		ws.detect_stall(task, auth.run_id, now).unwrap(),
		Stall::Reclaim
	);
	let replacement = ws.tasks[&task]
		.runs
		.values()
		.find(|r| r.phase == RunPhase::Ready)
		.unwrap()
		.id;
	assert_ne!(replacement, auth.run_id);
	let next = ws
		.acquire(task, replacement, "second", Duration::minutes(1), now)
		.unwrap();
	ws.leave(next, Leave::Retire, now).unwrap();
	ws.advance(task, now).unwrap();
	let state = &ws.tasks[&task];
	assert_eq!(state.task.all_retired_review_rounds, 1);
	assert_eq!(state.task.status, TaskStatus::WaitingForHuman);
	assert_eq!(
		state.messages.last().unwrap().board_kind,
		Some(BoardEntryKind::Question)
	);
	assert!(state.outcome().is_none());
}

#[test]
fn a_reply_is_both_a_turn_notice_and_the_same_searchable_message() {
	let (mut ws, runs) = participants(2, NOW);
	let (a, b) = (runs[0], runs[1]);
	let post = |body: &str, reply_to, board_kind| NewMessage {
		id: Uuid::new_v4().into(),
		reply_to,
		board_kind,
		body: body.into(),
		artifact_refs: Vec::new(),
	};
	let original = ws
		.post_run(
			a,
			post("Investigating", None, Some(BoardEntryKind::Announcement)),
			NOW,
		)
		.unwrap();
	let reply = ws
		.post_run(b, post("Which page?", Some(original.id), None), NOW)
		.unwrap();
	let person = ws.workspace.owner_identity_id;
	let board = ws.board(person, a.task_id, NOW).unwrap();
	assert_eq!(board.len(), 1);
	assert_eq!(board[0].message, ws.thread(person, a.task_id).unwrap()[0]);
	let next = ws.turn(a, NOW).unwrap().unwrap();
	assert!(
		matches!(next.notices[0].kind,NoticeKind::Mention{message_id,..} if message_id==reply.id)
	);
	assert!(ws.turn(a, NOW).unwrap().is_none());
	assert!(ws.thread(Uuid::new_v4().into(), a.task_id).is_err());
}

#[test]
fn each_wake_reason_is_visible_at_zero_workers_without_counting_a_run_twice() {
	use aidash_domain::{
		duties::{Definition, EventInput},
		identity::Principal,
	};
	let (mut ws, runs) = participants(1, NOW);
	let auth = runs[0];
	let owner = ws.workspace.owner_identity_id;
	let demand = |ws: &WorkspaceState, now| {
		worker_demand(
			[ws.actionable_units(now).unwrap()],
			SlotFacts {
				effective_ready: 0,
				most: 10,
			},
		)
	};
	let after = NOW + Duration::hours(1);
	let expired = demand(&ws, after);
	assert_eq!(
		(
			expired.expired_leases,
			expired.active_runs,
			expired.demand_slots
		),
		(1, 0, 1)
	);
	let next = ws
		.acquire(
			auth.task_id,
			auth.run_id,
			"takeover",
			Duration::minutes(1),
			after,
		)
		.unwrap();
	assert!(ws.admit(auth, after).is_err());
	assert_eq!(ws.tasks[&auth.task_id].grants[0].revoked_at, Some(after));
	ws.leave(next, Leave::ForHuman, after).unwrap();
	assert_eq!(demand(&ws, after).demand_slots, 0);
	ws.answer_run(auth.task_id, auth.run_id, owner, json!("edition 2"), after)
		.unwrap();
	let released = demand(&ws, after);
	assert_eq!(
		(
			released.released_waits,
			released.ready_runs,
			released.demand_slots
		),
		(1, 0, 1)
	);
	ws.stop_task(auth.task_id, owner, after).unwrap();
	assert_eq!(demand(&ws, after).undelivered_outcomes, 1);
	ws.task_mut(auth.task_id)
		.unwrap()
		.mark_delivered(after)
		.unwrap();
	let def:Definition=serde_json::from_value(json!({"title":"Inbox","goal":"Review inbox","trigger":{"trigger_kind":"webhook","trigger_config":{}}})).unwrap();
	let duty = ws
		.draft_duty(Principal::Person(owner), def.clone(), after)
		.unwrap();
	ws.enable_duty(owner, duty, &def, after).unwrap();
	ws.record_event(
		duty,
		EventInput {
			external_event_key: "one".into(),
			payload: json!({}),
		},
		None,
		after,
	)
	.unwrap();
	let due = demand(&ws, after);
	assert_eq!((due.due_duties, due.demand_slots), (1, 1));
	ws.stop_duty(owner, duty, after).unwrap();
	let new = NewTask {
		id: Uuid::new_v4().into(),
		workspace_id: ws.workspace.id,
		requester: owner,
		title: "Review".into(),
		goal: GoalText::parse("Read").unwrap(),
		limits: TaskLimits::default(),
		duty_event_id: None,
	};
	let agent = ws.tasks[&auth.task_id].agents.clone();
	ws.start_task(new, &agent, after).unwrap();
	let ready = demand(&ws, after);
	assert_eq!((ready.ready_runs, ready.demand_slots), (3, 3));
}

#[test]
fn waiting_for_the_estimate_creates_demand_only_when_it_fits() {
	let (mut ws, runs) = participants(1, NOW);
	let a = runs[0];
	let by = ws.workspace.owner_identity_id;
	let limit = |amount| crate::workspaces::Settings {
		monthly_budget_nanocredits: Some(Some(amount)),
		..Default::default()
	};
	let held = ws.tasks[&a.task_id].task.judge_headroom_nanocredits;
	ws.change_settings(by, limit(held + 6), NOW).unwrap();
	ws.wait_budget(a, 7, NOW).unwrap();
	assert_eq!(ws.actionable_units(NOW).unwrap().released_waits, 0);
	let take = |s: &mut WorkspaceState| {
		s.acquire(a.task_id, a.run_id, "resuming", Duration::minutes(1), NOW)
	};
	assert!(matches!(take(&mut ws), Err(Error::BudgetExhausted { .. })));
	ws.change_settings(by, limit(held + 7), NOW).unwrap();
	assert_eq!(ws.actionable_units(NOW).unwrap().released_waits, 1);
	let next = take(&mut ws).unwrap();
	assert_eq!(next.run_id, a.run_id);
	assert!(next.generation > a.generation);
	assert_eq!(ws.actionable_units(NOW).unwrap().released_waits, 0);
	assert!(ws.admit(a, NOW).is_err());
}

#[test]
fn a_task_cannot_pin_another_tasks_local_specialist_before_a_person_saves_it() {
	let (mut ws, runs) = participants(1, NOW);
	let person = ws.workspace.owner_identity_id;
	let new = NewTask {
		id: Uuid::new_v4().into(),
		workspace_id: ws.workspace.id,
		requester: person,
		title: "New".into(),
		goal: GoalText::parse("Read").unwrap(),
		limits: TaskLimits::default(),
		duty_event_id: None,
	};
	let specialist = ws
		.create_specialist(
			runs[0],
			NewSpecialist {
				agent: AgentRef {
					agent_id: "expert".into(),
					agent_version: "1".into(),
				},
				name: "Expert".into(),
				instructions: "Read the index".into(),
				uses: WorkingSet::default(),
			},
			NOW,
		)
		.unwrap();
	let pins = std::slice::from_ref(&specialist);
	assert!(ws.start_task(new.clone(), pins, NOW).is_err());
	ws.save_specialist(runs[0].task_id, &specialist, person)
		.unwrap();
	let task = ws.start_task(new, pins, NOW).unwrap();
	assert!(
		ws.tasks[&task]
			.runs
			.values()
			.all(|r| !r.is_task_local_specialist)
	);
}

#[test]
fn workspace_versions_pin_skill_content_and_plan_models_stay_personal() {
	use aidash_domain::{
		WorkspaceKind, model::ModelConfig, registry::Entry, workspace::WorkspaceSlug,
	};
	let (mut shared, _) = participants(1, NOW);
	let who = shared.workspace.owner_identity_id;
	let plan: ModelConfig = serde_json::from_value(json!({
		"provider":"chatgpt","plan_connection":"chatgpt","model_id":"plan-model",
		"endpoint":"https://api.openai.com/v1","context_window":128000,"modalities":["text"],"cost":{}
	}))
	.unwrap();
	assert!(matches!(
		shared.register_model(who, "Personal".into(), plan.clone(), None, NOW),
		Err(Error::ForbiddenBecause(_))
	));
	assert!(shared.models.is_empty());
	let personal = Workspace::new(
		Uuid::new_v4().into(),
		WorkspaceKind::Personal,
		who,
		WorkspaceSlug::parse("personal").unwrap(),
		"Personal",
		NOW,
	)
	.unwrap();
	let mut own = WorkspaceState::new(personal);
	own.register_model(who, "Personal".into(), plan, None, NOW)
		.unwrap();
	let mut skill: Entry = serde_json::from_value(json!({
		"id":"read-index","kind":"skill","version":"1.0.0",
		"name":{"en":"Index"},"description":{"en":"Read an index."},
		"config":{"instructions":"Look at the last page."}
	}))
	.unwrap();
	let saved = shared.save_skill(who, skill.clone(), NOW).unwrap();
	skill.config["instructions"] = json!("Changed");
	assert!(matches!(
		shared.save_skill(who, skill, NOW),
		Err(Error::Conflict(_))
	));
	assert_eq!(shared.skills["read-index@1.0.0"].sha256, saved.sha256);
	assert!(own.skills.is_empty());
}

#[test]
fn a_new_month_releases_a_deferred_review_without_double_counting() {
	let (mut ws, runs) = participants(1, NOW);
	let auth = runs[0];
	let held = ws.tasks[&auth.task_id].task.judge_headroom_nanocredits;
	ws.workspace.monthly_budget_nanocredits = Some(held + 1);
	let debit = charge(auth, Purpose::Work, 1);
	ws.reserve(debit.clone(), NOW).unwrap();
	ws.settle(debit.attempt_id, 1, NOW).unwrap();
	ws.leave(auth, Leave::Retire, NOW).unwrap();
	assert_eq!(ws.actionable_units(NOW).unwrap().released_waits, 0);
	let then = NOW + Duration::days(31);
	assert_eq!(ws.actionable_units(then).unwrap().released_waits, 1);
	let review = ws
		.acquire_next("next", Duration::minutes(1), then)
		.unwrap()
		.unwrap();
	assert_ne!(review.run_id, auth.run_id);
	assert_eq!(ws.tasks[&auth.task_id].task.all_retired_review_rounds, 1);
	let units = ws.actionable_units(then).unwrap();
	assert_eq!(
		(units.released_waits, units.active_runs, units.ready_runs),
		(0, 1, 0)
	);
}
