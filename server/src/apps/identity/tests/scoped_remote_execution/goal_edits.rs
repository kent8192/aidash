//! The Home must keep an ordinary Goal edit from stranding an active receiver.
use super::*;

async fn patch(p: &Pair, revision: i64, goal: Option<&str>) -> (u16, Value) {
	request(
		&p.aa,
		&p.token,
		"PATCH",
		&format!("/api/tasks/{}/goal", p.task),
		json!({"expected_revision":revision,"goal":goal}),
	)
	.await
}

async fn running(p: &Pair) -> aidash_domain::Task {
	for _ in 0..4 {
		p.step().await;
		let task = p.a.store.task(&TEST_FIXTURE, p.task).await.unwrap();
		if task.status == aidash_domain::TaskStatus::Running {
			return task;
		}
	}
	panic!("the receiver never claimed the Task");
}

#[rstest::rstest]
#[tokio::test]
async fn editing_before_activation_invalidates_the_old_admission(
	#[future(awt)]
	#[with(false, false, false, false, false, false, false, false)]
	scoped_pair: Pair,
) {
	let p = scoped_pair;
	let task = p.a.store.task(&TEST_FIXTURE, p.task).await.unwrap();
	let (status, changed) = patch(&p, task.revision, Some("Check the report")).await;
	assert_eq!(status, 200, "{changed}");
	assert_eq!(changed["goal"], "Check the report");
	let (status, body) = describe_from_receiver(&p).await;
	assert_eq!(status, 403, "{body}");
	p.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn adding_a_goal_cannot_strand_a_queued_or_running_receiver(
	#[future(awt)] scoped_pair: Pair,
) {
	let p = scoped_pair;
	let queued = p.a.store.task(&TEST_FIXTURE, p.task).await.unwrap();
	assert_eq!(queued.status, aidash_domain::TaskStatus::Open);
	let (status, body) = patch(&p, queued.revision, Some("Check another report")).await;
	assert_eq!(status, 409, "{body}");

	let held = running(&p).await;
	let (status, body) = patch(&p, held.revision, Some("Check another report")).await;
	assert_eq!(status, 409, "{body}");
	let (status, unchanged) = patch(&p, held.revision, None).await;
	assert_eq!(status, 200, "{unchanged}");
	assert_eq!(unchanged["edits"], json!([]));
	assert_eq!(unchanged["verdicts"], json!([]));

	for _ in 0..10 {
		if p.run().await.phase().is_terminal() {
			break;
		}
		p.step().await;
	}
	let run = p.run().await;
	assert_eq!(run.phase().as_str(), "COMPLETED", "{:?}", run.causes);
	let completed = p.a.store.task(&TEST_FIXTURE, p.task).await.unwrap();
	assert_eq!(completed.status, aidash_domain::TaskStatus::Completed);
	assert_eq!(completed.goal, None);
	let snapshot =
		p.a.store
			.snapshot(&TEST_FIXTURE, held.thread_id)
			.await
			.unwrap();
	assert_eq!(
		snapshot
			.messages
			.iter()
			.filter(|message| message.completion.is_some())
			.count(),
		1
	);
	p.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn only_a_live_execution_pins_the_current_goal(
	#[future(awt)]
	#[with(false, false, true)]
	scoped_pair: Pair,
) {
	let mut p = scoped_pair;
	let original = "Report whether the chart shows nine units";
	let task = p.a.store.task(&TEST_FIXTURE, p.task).await.unwrap();
	let (status, initial) = patch(&p, task.revision, Some(original)).await;
	assert_eq!(status, 200, "{initial}");
	let grants = format!("/api/tasks/{}/remote-grants", p.task);
	let (status, prepared) = request(
		&p.aa,
		&p.token,
		"POST",
		&grants,
		json!({"id":p.grant,"node_id":node_of(&p.b),"agent":{"id":"research","version":"1.0.0"},
			"ttl_seconds":300,"semantic":{"mode":"disabled"}}),
	)
	.await;
	assert_eq!(status, 200, "{prepared}");
	let (status, started) = request(&p.aa, &p.token, "POST", &p.activation(), json!({})).await;
	assert_eq!(status, 200, "{started}");
	p.admission = serde_json::from_value(started["admission_id"].clone()).unwrap();
	let held = running(&p).await;

	for goal in [Some("Report whether the chart shows ten units"), None] {
		let (status, body) = patch(&p, held.revision, goal).await;
		assert_eq!(status, 409, "{body}");
		assert!(body["error"].as_str().unwrap().contains("Remote Grant"));
	}
	let (status, unchanged) = patch(&p, held.revision, Some(original)).await;
	assert_eq!(status, 200, "{unchanged}");
	assert_eq!(unchanged, initial);
	let (status, description) = describe_from_receiver(&p).await;
	assert_eq!(status, 200, "{description}");
	assert_eq!(description["task"]["goal"], original);

	let (status, revoked) = request(
		&p.aa,
		&p.token,
		"POST",
		&format!("{grants}/{}/revoke", p.grant),
		json!({}),
	)
	.await;
	assert_eq!(status, 200, "{revoked}");
	let (status, changed) = patch(&p, held.revision, None).await;
	assert_eq!(status, 200, "{changed}");
	assert_eq!(changed["edits"].as_array().unwrap().len(), 2);
	assert!(changed["goal"].is_null());
	p.close().await;
}
