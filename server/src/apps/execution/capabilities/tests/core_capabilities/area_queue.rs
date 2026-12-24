//! Duty runs use the Node Scratch Space even while another Run is waiting.
use super::*;
use aidash_domain::{RunPhase, nodes::NodeAddress};
use aidash_server::apps::workspaces::services::duties::pass;
use aidash_server::database::fixture::PoolFixture as _;
use aidash_server::database::test_root;
use chrono::{Duration as Span, Utc};

/// The execution of `task`.
async fn execution(c: &CoreFixture, task: Uuid) -> Uuid {
	sqlx::query_scalar("SELECT id FROM task_executions WHERE task_id = $1")
		.bind(task)
		.fetch_one(c.f.store.pool.fixture_driver())
		.await
		.unwrap()
}

/// A Duty's next Run can be leased while the preceding Run waits for a Task.
#[rstest::rstest]
#[tokio::test]
async fn a_duty_task_asleep_on_task_wait_does_not_hold_back_the_next(
	#[future] capability_fixture: CoreFixture,
) {
	// Arrange: a Duty's tick started a Task, whose execution sleeps in
	// `task_wait` (as the harness leaves it).
	let c = capability_fixture.await;
	let node = NodeAddress::derived(c.f.config.deployment.as_str(), "acme");
	let origin = aidash_server::database::test_root(async |outside| {
		c.f.store.task(outside, &TEST_FIXTURE, c.task).await
	})
	.await
	.unwrap()
	.thread_id;
	let (status, duty) = request(
		&c.app,
		&c.token,
		"POST",
		&format!("/api/threads/{origin}/duties"),
		json!({
			"title": "CI watcher",
			"mission": "Report what CI says.",
			"procedure":"Read the latest CI result.",
			"goal":"Legacy instruction.",
			"agent": {"id": "research", "version": "1.1.0"},
			"trigger": {"kind": "interval", "every_seconds": 3600},
		}),
	)
	.await;
	assert_eq!(status, 200, "{duty}");
	let id: Uuid = serde_json::from_value(duty["id"].clone()).unwrap();
	let due = Utc::now() - Span::seconds(90);
	sqlx::query(
		"UPDATE duties SET anchor = $1 - interval '1 day', next_scheduled_at = $1, next_fire_at = $1 WHERE id = $2",
	)
	.bind(due)
	.bind(id)
	.execute(c.f.store.pool.fixture_driver())
	.await
	.unwrap();
	let first = test_root(async |outside| pass(outside, &c.f, Utc::now()).await)
		.await
		.unwrap();
	assert_eq!(first.started.len(), 1, "{first:?}");
	let asleep = execution(&c, first.started[0]).await;
	let root = aidash_server::database::test_root(async |outside| {
		c.f.store.run(outside, &TEST_FIXTURE, asleep).await
	})
	.await
	.unwrap();
	assert_eq!(root.agent_id, aidash_domain::tool::conductor::ID);
	assert_eq!(root.phase(), RunPhase::Waiting);
	assert_eq!(root.step, 0);
	assert_ne!(root.thread_id, origin);
	let task = aidash_server::database::test_root(async |outside| {
		c.f.store
			.task(outside, &TEST_FIXTURE, first.started[0])
			.await
	})
	.await
	.unwrap();
	assert_eq!(task.goal.as_deref(), Some("Read the latest CI result."));
	assert!(
		root.recovery.team_wait,
		"host handed the procedure to the Entry Point"
	);
	let child = root.recovery.team_tasks[0];
	let child_run = {
		let before = execution(&c, child).await;
		aidash_server::database::test_root(async |outside| {
			c.f.store.run(outside, &TEST_FIXTURE, before).await
		})
		.await
	}
	.unwrap();
	assert_eq!(child_run.agent_id, "research");
	// The procedure reaches the Entry Point as its team notice (#1384).
	let inputs = test_root(async |outside| {
		c.f.store
			.run_inputs(outside, &TEST_FIXTURE, child_run.id)
			.await
	})
	.await
	.unwrap();
	assert!(
		inputs
			.iter()
			.any(|input| input.idempotency_key.starts_with("team-notice:")
				&& input.content.contains("Goal: Read the latest CI result.")),
		"{inputs:?}"
	);
	// The next invocation can use a registered version while the first keeps its team.
	let reference = json!({"id":"ci-team","version":"1.0.0"});
	let entries = ["reviewer", "checker"];
	let document = json!({
		"participants":entries.map(|id| json!({"id":id,"agent":"research@1.1.0","why":"Read CI results"})),
		"threads":[],"entry_points":entries,"exit_points":entries,"why_entry_exit":"Review CI changes"
	});
	let playbook_topology: aidash_domain::topology::Topology =
		serde_json::from_value(document.clone()).unwrap();
	let playbook =
		aidash_domain::playbook::Playbook::from_topology(&playbook_topology, "Review CI");
	let (status,registered) = request(&c.app,&c.token,"POST","/api/registry",json!({"id":"ci-team","version":"1.0.0","kind":"playbook","name":{"en":"CI team"},"description":{"en":"Review CI"},"config":playbook})).await;
	assert_eq!(status, 200, "{registered}");
	let (status, approved) = request(
		&c.app,
		&c.token,
		"POST",
		"/api/authorization/acme/catalog",
		json!({"node":node.node,"entry":reference,"expected_revision":0,"enabled":true,"scope":"node"}),
	)
	.await;
	assert_eq!(status, 200, "{approved}");
	let (status, updated) = request(
		&c.app,
		&c.token,
		"PATCH",
		&format!("/api/duties/{id}"),
		json!({"playbook":reference,"task_model":{"model":{"id":"model","version":"1.0.0"}}}),
	)
	.await;
	assert_eq!(status, 200, "{updated}");
	assert!(updated["agent"].is_null());
	assert_eq!(updated["playbook"], reference);
	// Act: the Duty is run again while its Task sleeps.
	let (status, second) = request(
		&c.app,
		&c.token,
		"POST",
		&format!("/api/duties/{id}/run-now"),
		json!({}),
	)
	.await;
	assert_eq!(status, 200, "{second}");
	let next = execution(
		&c,
		serde_json::from_value(second["task_id"].clone()).unwrap(),
	)
	.await;
	// Assert: both Runs use this Node's default Scratch Space.
	let spaces: Vec<(Uuid, bool)> = sqlx::query_as(
		"SELECT s.id, s.is_default FROM task_executions r
		 JOIN threads t ON t.id = r.thread_id AND t.tenant = r.tenant
		 JOIN scratch_spaces s ON s.id = t.scratch_space_id AND s.tenant = t.tenant
		 WHERE r.id IN ($1, $2)",
	)
	.bind(asleep)
	.bind(next)
	.fetch_all(c.f.store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(spaces.len(), 2, "{spaces:?}");
	assert_eq!(spaces[0], spaces[1]);
	assert!(spaces[0].1);
	let mut leased = vec![];
	for _ in 0..8 {
		let Some(run) = c.f.store.lease_run(Uuid::new_v4(), 30).await.unwrap() else {
			break;
		};
		leased.push(run.id);
	}
	let second_root = aidash_server::database::test_root(async |outside| {
		c.f.store.run(outside, &TEST_FIXTURE, next).await
	})
	.await
	.unwrap();
	assert_ne!(second_root.thread_id, root.thread_id);
	let (status, team) = request(
		&c.app,
		&c.token,
		"GET",
		&format!("/api/threads/{}/topology", second_root.thread_id),
		Value::Null,
	)
	.await;
	assert_eq!(status, 200, "{team}");
	assert_eq!(
		team["topology"]["document"]["entry_points"],
		document["entry_points"]
	);
	assert_eq!(second_root.phase(), RunPhase::Waiting);
	assert_eq!(second_root.step, 0);
	assert!(second_root.recovery.team_wait);
	assert_eq!(second_root.recovery.team_tasks.len(), 2);
	let mut copies = Vec::new();
	for task in &second_root.recovery.team_tasks {
		let participant = execution(&c, *task).await;
		assert!(leased.contains(&participant), "{leased:?}");
		let inputs = test_root(async |outside| {
			c.f.store
				.run_inputs(outside, &TEST_FIXTURE, participant)
				.await
		})
		.await
		.unwrap();
		let notices: Vec<_> = inputs
			.iter()
			.filter(|input| input.idempotency_key.starts_with("team-notice:"))
			.collect();
		assert_eq!(notices.len(), 1);
		copies.push(notices[0].content.clone());
	}
	assert_eq!(copies[0], copies[1]);
	assert!(copies[0].contains("Report what CI says."));
	assert!(copies[0].contains("Goal: Read the latest CI result."));
	let (status, board) = request(
		&c.app,
		&c.token,
		"GET",
		&format!("/api/nodes/{}/kanban", node.node),
		Value::Null,
	)
	.await;
	assert_eq!(status, 200, "{board}");
	let stack = board["duty_stacks"][id.to_string()].as_array().unwrap();
	assert_eq!(stack.len(), 2);
	assert!(
		stack
			.iter()
			.all(|c| c["conducted"] == true && c["column"] == "doing")
	);
	assert!(leased.contains(&child_run.id), "{leased:?}");

	// Every open Card remains visible alongside the five most recently closed Cards.
	let mut closed = Vec::new();
	for _ in 0..6 {
		let (status, started) = request(
			&c.app,
			&c.token,
			"POST",
			&format!("/api/duties/{id}/run-now"),
			json!({}),
		)
		.await;
		assert_eq!(status, 200, "{started}");
		let task: Uuid = serde_json::from_value(started["task_id"].clone()).unwrap();
		let mut tx =
			c.f.store
				.pool
				.begin(&aidash_application::tenancy::TEST_FIXTURE)
				.await
				.unwrap();
		aidash_server::database::lock_order::execute_update_for_mode(
			&mut *tx,
			aidash_server::database::lock_order::LockResource::Tasks,
			vec![aidash_server::database::lock_order::LockKey::Uuid(task)],
			aidash_server::database::lock_order::LockMode::NoKeyUpdate,
			true,
			|update| {
				update.value("status", "COMPLETED").and_where(
					reinhardt::query::Expr::col("id").eq(reinhardt::query::Expr::value(task)),
				);
			},
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
		closed.push(started["thread_id"].clone());
	}
	let (status, board) = request(
		&c.app,
		&c.token,
		"GET",
		&format!("/api/nodes/{}/kanban", node.node),
		Value::Null,
	)
	.await;
	assert_eq!(status, 200, "{board}");
	let stack = board["duty_stacks"][id.to_string()].as_array().unwrap();
	assert_eq!(stack.len(), 7, "{stack:?}");
	let visible_closed: Vec<_> = stack
		.iter()
		.filter(|card| card["column"] == "ended")
		.map(|card| card["thread_id"].clone())
		.collect();
	assert_eq!(
		visible_closed,
		closed.into_iter().rev().take(5).collect::<Vec<_>>()
	);
	c.close().await;
}
