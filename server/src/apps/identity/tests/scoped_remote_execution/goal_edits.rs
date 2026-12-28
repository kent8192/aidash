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

async fn task_at_home(p: &Pair, id: Uuid) -> aidash_domain::Task {
	aidash_server::database::test_root(async |outside| {
		p.a.store.task(outside, &TEST_FIXTURE, id).await
	})
	.await
	.unwrap()
}

async fn running(p: &Pair) -> aidash_domain::Task {
	for _ in 0..4 {
		p.step().await;
		let task = task_at_home(p, p.task).await;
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
	let task = task_at_home(&p, p.task).await;
	let (status, changed) = patch(&p, task.revision, Some("Check the report")).await;
	assert_eq!(status, 200, "{changed}");
	assert_eq!(changed["goal"], "Check the report");
	let (status, body) = describe_from_receiver(&p).await;
	assert_eq!(status, 403, "{body}");
	p.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn an_unclaimed_run_pins_the_goal_before_and_after_a_lost_activation_reply(
	#[future(awt)]
	#[with(false, false, false, false, false, false, false, false)]
	scoped_pair: Pair,
) {
	let p = scoped_pair;
	let original = task_at_home(&p, p.task).await;
	let (entered, release) = p
		.peers
		.activation_reply
		.get_or_init(|| (Notify::new(), Notify::new()));
	*p.drop_reply.lock().await = Some("execution.activate".into());
	let path = p.activation();
	let (activation, during) =
		tokio::join!(request(&p.aa, &p.token, "POST", &path, json!({})), async {
			tokio::time::timeout(std::time::Duration::from_secs(60), entered.notified())
				.await
				.expect("receiver reached the activation response");
			assert_eq!(p.run().await.id, p.admission);
			let queued = task_at_home(&p, p.task).await;
			assert_eq!(queued.status, aidash_domain::TaskStatus::Open);
			assert!(queued.owner.is_none());
			let result = patch(&p, original.revision, Some("Replace the report")).await;
			release.notify_one();
			result
		});
	assert_eq!(during.0, 409, "{during:?}");
	assert!(
		p.drop_reply.lock().await.is_none(),
		"the receiver committed activation"
	);
	assert!(activation.0 >= 400, "{activation:?}");
	let (status, body) = patch(&p, original.revision, Some("Replace the report")).await;
	assert_eq!(status, 409, "{body}");
	let unchanged = task_at_home(&p, p.task).await;
	assert_eq!(unchanged.revision, original.revision);
	assert_eq!(unchanged.goal, original.goal);
	assert_eq!(running(&p).await.id, p.task);
	p.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn adding_a_goal_cannot_strand_a_queued_or_running_receiver(
	#[future(awt)] scoped_pair: Pair,
) {
	let p = scoped_pair;
	let queued = task_at_home(&p, p.task).await;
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
	let completed = task_at_home(&p, p.task).await;
	assert_eq!(completed.status, aidash_domain::TaskStatus::Completed);
	assert_eq!(completed.goal, None);
	let snapshot = aidash_server::database::test_root(async |outside| {
		p.a.store
			.snapshot(outside, &TEST_FIXTURE, held.thread_id)
			.await
	})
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
	let task = task_at_home(&p, p.task).await;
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

/// Exercise the signed command route. A legacy parent only checks the 400 and
/// delegation_refusal fields, never the new Home's precise diagnostic code.
#[rstest::rstest]
#[tokio::test]
async fn legacy_parent_recognizes_a_pinned_child_goal_as_a_definite_refusal(
	#[future(awt)] scoped_pair: Pair,
) {
	use aidash_domain::coordination::task::TaskRefusal;
	use aidash_domain::federation::execution::{ReceiverRefusal, Refusal, RemoteDelegationRefusal};

	let p = scoped_pair;
	p.list_onward_tools().await;
	let home = Home::new(p.b.clone(), p.run().await);
	let child = aidash_server::database::test_root(async |outside| {
		home.create_task(
			outside,
			"legacy-child",
			&NewTask {
				task_model: None,
				title: "Delegated report".into(),
				description: "Check the report".into(),
				goal: None,
				requirements: json!({}),
				dependencies: vec![],
				parent_id: Some(p.task),
			},
		)
		.await
	})
	.await
	.unwrap();
	let grant = Uuid::new_v4();
	let grants = format!("/api/tasks/{}/remote-grants", child.id);
	let (status, prepared) = request(
		&p.aa,
		&p.token,
		"POST",
		&grants,
		json!({"id":grant,"node_id":node_of(&p.b),"agent":{"id":"research","version":"1.0.0"},
            "ttl_seconds":300,"semantic":{"mode":"disabled"}}),
	)
	.await;
	assert_eq!(status, 200, "{prepared}");
	let (status, started) = request(
		&p.aa,
		&p.token,
		"POST",
		&format!("{grants}/{grant}/activate"),
		json!({}),
	)
	.await;
	assert_eq!(status, 200, "{started}");
	let before = task_at_home(&p, child.id).await;
	let parent = p.run().await;
	let (status, body) = command_refusals::command(
		&p,
		"child_goal",
		json!({"key":"edit-active-child","child":child.id,"goal":"Replace the report"}),
	)
	.await;
	assert_eq!(status, 400, "{body}");
	let raw = &body["delegation_refusal"];
	assert_eq!(
		raw,
		&json!({"kind":"target_refused","reason":{"receiver_refused":{"code":"unclassified"}}})
	);
	let legacy: RemoteDelegationRefusal = serde_json::from_value(raw.clone()).unwrap();
	assert_eq!(
		legacy.into_task_refusal(),
		TaskRefusal::TargetRefused(Refusal::ReceiverRefused(ReceiverRefusal::Unclassified))
	);
	assert_eq!(body["tool_refusal"], true);
	assert_eq!(body["code"], "remote_goal_pinned");
	let after = task_at_home(&p, child.id).await;
	assert_eq!(after.goal, before.goal);
	assert_eq!(after.revision, before.revision);
	let unchanged = p.run().await;
	assert_eq!(unchanged.control, parent.control);
	assert_eq!(unchanged.phase(), parent.phase());
	p.close().await;
}
