//! A final answer given while the only open children are Unassigned Tasks
//! (#772): the model is told once, then those its Run created are abandoned as
//! the parent completes, and a person is asked about the rest.
use super::*;
use aidash_domain::unassigned::UnassignedTask;

fn task(n: u128, abandonable: bool, handed_over: bool) -> UnassignedTask {
	UnassignedTask {
		id: Uuid::from_u128(n),
		title: format!("Task {n}"),
		abandonable,
		handed_over,
	}
}

fn children(open: u64, failed: bool, unassigned: Vec<UnassignedTask>) -> ChildTaskSummary {
	ChildTaskSummary {
		has_pending: open > 0,
		has_failed: failed,
		open_tasks: open,
		unassigned,
		terminal_fingerprint: [0; 16],
		declared_outcomes: Vec::new(),
	}
}

fn set_children(fixture: &Fixture, summary: ChildTaskSummary) {
	*fixture.backend.0.child_summary.lock().unwrap() = Some(summary);
}

fn answer(run: &mut Run, text: &str) {
	run.state = RunState::ToolCall(Box::new(ToolCallState {
		response: ModelResponse {
			text: text.into(),
			usage_complete: true,
			..Default::default()
		},
		..Default::default()
	}));
}

fn calls(fixture: &Fixture, name: &str) -> usize {
	fixture
		.backend
		.0
		.calls
		.lock()
		.unwrap()
		.iter()
		.filter(|&&call| call == name)
		.count()
}

fn told(fixture: &Fixture) -> Vec<Uuid> {
	fixture
		.run
		.context
		.events()
		.filter_map(|event| match event {
			ContextEvent::UnassignedTasksTold { tasks, .. } => Some(tasks.iter().map(|t| t.id)),
			_ => None,
		})
		.flatten()
		.collect()
}

#[rstest]
#[tokio::test]
async fn a_final_answer_beside_an_unassigned_task_is_held_and_the_model_is_told(
	mut fixture: Fixture,
) {
	set_children(&fixture, children(1, false, vec![task(1, true, false)]));
	answer(&mut fixture.run, "All done.");
	let step = fixture.run.step;
	advance_sources(&mut fixture).await.unwrap();
	let (event, saved) = last_write(&fixture);
	assert_eq!(event, "execution.unassigned_tasks_told");
	assert_eq!(saved.phase(), RunPhase::Thinking);
	// The notice uses one step, publishes nothing and completes nothing.
	assert_eq!(saved.step, step + 1);
	assert_eq!(calls(&fixture, "home.output"), 0);
	assert_eq!(calls(&fixture, "home.complete"), 0);
	assert!(fixture.backend.0.published.lock().unwrap().is_empty());
	assert!(matches!(
		saved.context.events().last(),
		Some(ContextEvent::UnassignedTasksTold { tasks })
			if tasks.len() == 1
				&& tasks[0].id == Uuid::from_u128(1)
	));
}

#[rstest]
#[tokio::test]
async fn the_next_final_answer_abandons_what_the_run_created(mut fixture: Fixture) {
	set_children(&fixture, children(1, false, vec![task(1, true, false)]));
	answer(&mut fixture.run, "All done.");
	advance_sources(&mut fixture).await.unwrap();
	fixture.run = last_write(&fixture).1;
	answer(&mut fixture.run, "All done, twice.");
	advance_sources(&mut fixture).await.unwrap();
	assert_eq!(fixture.run.phase(), RunPhase::Completed);
	assert_eq!(
		*fixture.backend.0.completed_abandoning.lock().unwrap(),
		[vec![Uuid::from_u128(1)]]
	);
	// The Home adds their names from what it commits (#1952).
	assert_eq!(
		*fixture.backend.0.published.lock().unwrap(),
		["All done, twice."]
	);
}

#[rstest]
#[tokio::test]
async fn asking_a_person_about_unassigned_work_resumes_the_run(mut fixture: Fixture) {
	set_children(&fixture, children(1, false, vec![task(1, false, false)]));
	answer(&mut fixture.run, "All done.");
	advance_sources(&mut fixture).await.unwrap();
	fixture.run = last_write(&fixture).1;
	answer(&mut fixture.run, "The Task still needs a person.");
	advance_sources(&mut fixture).await.unwrap();
	let (_, saved) = last_write(&fixture);
	assert!(matches!(saved.state, RunState::Waiting(_)));
	fixture.run = saved;
	fixture
		.backend
		.0
		.human
		.lock()
		.unwrap()
		.as_mut()
		.unwrap()
		.response = Some(json!({"answer": "Done"}));
	advance_sources(&mut fixture).await.unwrap();
	assert_eq!(fixture.run.phase(), RunPhase::Thinking);
	set_children(&fixture, children(0, false, vec![]));
	// The answer allows one final model turn and completion.
	advance_sources(&mut fixture).await.unwrap();
	advance_sources(&mut fixture).await.unwrap();
	assert_eq!(fixture.run.phase(), RunPhase::Completed);
}

#[rstest]
#[tokio::test]
async fn early_abandonment_is_left_to_the_home_to_name(mut fixture: Fixture) {
	set_children(
		&fixture,
		children(2, false, vec![task(1, true, false), task(2, true, true)]),
	);
	answer(&mut fixture.run, "First answer.");
	advance_sources(&mut fixture).await.unwrap();
	fixture.run = last_write(&fixture).1;
	answer(&mut fixture.run, "Second answer.");
	advance_sources(&mut fixture).await.unwrap();
	fixture.run = last_write(&fixture).1;
	// Simulate a worker restart using the persisted state and recovery payload.
	let pending =
		aidash_domain::run_state::encode(&fixture.run.state, &fixture.run.recovery).unwrap();
	let (state, recovery) = aidash_domain::run_state::decode(fixture.run.phase(), pending).unwrap();
	fixture.run.state = state;
	fixture.run.recovery = recovery;
	set_children(&fixture, children(0, false, vec![]));
	answer(&mut fixture.run, "Finished.");
	advance_sources(&mut fixture).await.unwrap();
	assert_eq!(
		fixture.backend.0.published.lock().unwrap().last().unwrap(),
		"Finished."
	);
	assert_eq!(
		*fixture.backend.0.completed_abandoning.lock().unwrap(),
		[Vec::<Uuid>::new()]
	);
}

#[rstest]
#[case::first_attempt(false)]
#[case::resumed_finalization(true)]
#[tokio::test]
async fn a_rejected_completion_without_a_visible_blocker_waits_for_a_person(
	mut fixture: Fixture,
	#[case] resumed: bool,
) {
	answer(&mut fixture.run, "The answer must stay private.");
	if resumed {
		*fixture.backend.0.complete_error.lock().unwrap() = Some(Error::NodeUnreachable {
			node: "aidash://home".into(),
			after_effect: true,
		});
		assert!(matches!(
			advance_sources(&mut fixture).await,
			Err(Error::NodeUnreachable {
				after_effect: true,
				..
			})
		));
		assert!(fixture.run.context.final_completion.is_some());
		assert_eq!(calls(&fixture, "home.human_request"), 0);
		fixture.run.state.tool_mut().unwrap().finalizing = true;
	}
	*fixture.backend.0.complete_error.lock().unwrap() = Some(Error::UnresolvedChildren);
	advance_sources(&mut fixture).await.unwrap();

	let (event, saved) = last_write(&fixture);
	assert_eq!(event, "execution.waiting");
	assert!(matches!(
		&saved.state,
		RunState::Waiting(wait) if matches!(
			wait.as_ref(),
			WaitingState::Human { answer_by: None, .. }
		)
	));
	assert!(saved.context.final_completion.is_none());
	assert!(saved.context.final_settlement.is_none());
	assert!(fixture.backend.0.published.lock().unwrap().is_empty());
	assert!(fixture.backend.0.abandoned.lock().unwrap().is_empty());
	assert!(told(&fixture).is_empty());
	assert_eq!(
		calls(&fixture, "home.complete"),
		if resumed { 2 } else { 1 }
	);
	assert_eq!(calls(&fixture, "home.human_request"), 1);
	let request = fixture.backend.0.human.lock().unwrap().clone().unwrap();
	assert_eq!(request.kind, "INFORMATION_REQUEST");
	assert!(!request.prompt.contains("The answer must stay private"));
	assert_eq!(
		fixture.backend.0.human_key.lock().unwrap().as_deref(),
		Some(format!("{}:0:unresolved_children", fixture.run.id).as_str())
	);
}

#[rstest]
#[case::unresolved(Error::UnresolvedChildren)]
#[case::conflict(Error::Conflict("task changed".into()))]
#[tokio::test]
async fn a_conflict_from_complete_reaches_the_same_decision(
	mut fixture: Fixture,
	#[case] error: Error,
) {
	// The check saw nothing pending; a child was created before the commit.
	answer(&mut fixture.run, "All done.");
	*fixture.backend.0.complete_error.lock().unwrap() = Some(error);
	// Read once at the check, then again after the conflict.
	fixture.backend.0.child_summaries.lock().unwrap().extend([
		children(0, false, vec![]),
		children(1, false, vec![task(7, true, false)]),
	]);
	advance_sources(&mut fixture).await.unwrap();
	let (event, saved) = last_write(&fixture);
	assert_eq!(event, "execution.unassigned_tasks_told");
	assert_eq!(saved.phase(), RunPhase::Thinking);
}

#[rstest]
#[case::a_task_of_its_own(true, 3600)]
#[case::only_other_childrens_tasks(false, 300)]
#[tokio::test]
async fn the_ceiling_of_the_internal_wait_rechecks_children_without_a_model_call(
	mut fixture: Fixture,
	#[case] owned: bool,
	#[case] seconds: i64,
) {
	// The next look comes as late as #644's ceiling allows for what can wake it.
	Arc::get_mut(&mut fixture.backend.0)
		.unwrap()
		.owned_tasks_pending
		.store(owned, Ordering::Release);
	set_children(&fixture, children(1, false, vec![]));
	let past = chrono::Utc::now() - chrono::Duration::minutes(1);
	fixture.run.state = RunState::Waiting(Box::new(WaitingState::TaskWait {
		wake_at: past,
		cursor: 0,
		resume: ResumeState::Thinking(ThinkingState::default()),
	}));
	let step = fixture.run.step;
	let inferred = calls(&fixture, "provider.infer");
	advance_sources(&mut fixture).await.unwrap();
	let (event, saved) = last_write(&fixture);
	assert_eq!(event, "execution.waiting_for_thread");
	assert_eq!(saved.step, step);
	assert_eq!(calls(&fixture, "provider.infer"), inferred);
	let RunState::Waiting(waiting) = &saved.state else {
		panic!("expected the Run to keep waiting");
	};
	let WaitingState::TaskWait { wake_at, .. } = **waiting else {
		panic!("expected a thread wait");
	};
	let before = chrono::Utc::now();
	assert!(wake_at > before + chrono::Duration::seconds(seconds - 60));
	assert!(wake_at <= before + chrono::Duration::seconds(seconds));
}

#[rstest]
#[tokio::test]
async fn abandoning_needs_task_abandon_for_each_task_and_a_refusal_changes_nothing(
	mut fixture: Fixture,
) {
	set_children(&fixture, children(1, false, vec![task(1, true, false)]));
	answer(&mut fixture.run, "All done.");
	advance_sources(&mut fixture).await.unwrap();
	fixture.run = last_write(&fixture).1;
	let state = Arc::get_mut(&mut fixture.backend.0).unwrap();
	state.scoped = true;
	state.denied_action = Some("task.abandon");
	answer(&mut fixture.run, "All done, twice.");
	let refused = advance_sources(&mut fixture).await;
	assert!(matches!(
		refused,
		Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::PolicyDenied
		))
	));
	assert!(
		fixture
			.backend
			.0
			.actions
			.lock()
			.unwrap()
			.iter()
			.any(|action| action == "task.abandon")
	);
	assert_eq!(calls(&fixture, "home.complete"), 0);
	assert!(fixture.backend.0.published.lock().unwrap().is_empty());
}

async fn wake_result(fixture: &mut Fixture, summary: ChildTaskSummary) -> Value {
	// A remote Home keeps the children's fingerprint, so one read serves the wake.
	let state = Arc::get_mut(&mut fixture.backend.0).unwrap();
	state.remote_home = true;
	*state.child_summary.lock().unwrap() = Some(summary);
	fixture.run.state = RunState::Waiting(Box::new(WaitingState::TaskWait {
		wake_at: chrono::Utc::now() - chrono::Duration::seconds(1),
		cursor: 0,
		resume: ResumeState::ToolCall(Box::default()),
	}));
	advance_sources(fixture).await.unwrap();
	let RunState::ToolCall(state) = &fixture.run.state else {
		panic!("the wait did not return to its call")
	};
	state.wait_result.clone().expect("a wake result")
}

#[rstest]
#[tokio::test]
async fn the_wake_result_lists_unassigned_tasks_when_there_are_any(mut fixture: Fixture) {
	let result = wake_result(&mut fixture, children(2, false, vec![task(1, true, false)])).await;
	assert_eq!(result["reason"], "ceiling");
	// One Task is running and one is Unassigned: only the first is open work,
	// as the local count has it.
	assert_eq!(result["open_tasks"], 1);
	assert_eq!(
		result["unassigned_tasks"],
		json!([{"id": Uuid::from_u128(1), "title": "Task 1"}])
	);
}

#[rstest]
#[tokio::test]
async fn a_run_on_another_node_leaves_the_task_abandon_check_to_its_home(mut fixture: Fixture) {
	let state = Arc::get_mut(&mut fixture.backend.0).unwrap();
	state.scoped = true;
	state.remote_home = true;
	state.denied_action = Some("task.abandon");
	set_children(&fixture, children(1, false, vec![task(1, true, false)]));
	answer(&mut fixture.run, "All done.");
	advance_sources(&mut fixture).await.unwrap();
	fixture.run = last_write(&fixture).1;
	answer(&mut fixture.run, "All done, twice.");
	advance_sources(&mut fixture).await.unwrap();
	assert!(
		!fixture
			.backend
			.0
			.actions
			.lock()
			.unwrap()
			.iter()
			.any(|action| action == "task.abandon")
	);
	assert_eq!(
		*fixture.backend.0.completed_abandoning.lock().unwrap(),
		[vec![Uuid::from_u128(1)]]
	);
}
