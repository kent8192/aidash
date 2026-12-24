//! A person hands out the open Task of an active Subnode (#2243, ADR 0256).
//!
//! The permission check reads the Subnode and the claim locks it, after the Task
//! and the Run. These tests run with the lock order enforced.
use super::*;
use aidash_server::database::fixture::PoolFixture as _;
use aidash_server::database::lock_order::{self, LockKey, LockMode, LockResource};
use reinhardt::query::{Alias, Expr, ExprTrait as _, Query};

const MEMBERS: [&str; 2] = ["subnode-leader", "subnode-second"];
const EXTERNAL: &str = "claude-ext";

/// How the person hands the Task to a member.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Handover {
	Claim,
	Delegate,
	/// The seat path of a Topology, which no route calls directly.
	ExternalSeat,
}

/// What another transaction commits while the claim waits for the Subnode.
#[derive(Clone, Copy, Debug)]
enum Change {
	Dissolve,
	RemoveMember,
}

struct OpenTask {
	rig: SubnodeRig,
	subnode: Uuid,
	thread: Uuid,
	task: Uuid,
}

/// A Subnode whose leader created a Task that nobody took yet.
async fn open_task(
	f: &aidash_server::federation::Federation,
	app: &common::TestApplication,
	handover: Handover,
) -> OpenTask {
	let rig = SubnodeRig::new(f, app, &MEMBERS, true).await;
	let mut tools = SUBNODE_TOOLS.to_vec();
	tools.push("task_create");
	let (subnode, thread, parent, leader) = rig.subnode_with_tools(&tools).await;
	let subnode: Uuid = subnode.as_str().unwrap().parse().unwrap();
	// A child also locks its parent Task while the leader holds the Subnode.
	let created = rig
		.call(
			leader,
			"task_create",
			json!({"title":"Open work","description":"Nobody took it yet","parent_id":parent}),
			"create-open-work",
		)
		.await;
	let task: Uuid = created["id"].as_str().unwrap().parse().unwrap();
	if handover == Handover::ExternalSeat {
		let entry = json!({
			"id": EXTERNAL, "version": "1.0.0", "kind": "external_agent",
			"name": {"en": "Claude Ext"}, "description": {"en": "ACP external agent seat"},
			"config": {"harness": "claude_code", "model": "claude-sonnet-4-5", "guidance": "Work."}
		});
		let (status, body) = request(app, &rig.token, "POST", "/api/registry", entry).await;
		assert_eq!(status, 200, "register: {body}");
		let (status, body) = request(
			app,
			&rig.token,
			"POST",
			"/api/authorization/acme/catalog/approvals",
			json!({"node": rig.node.node.as_str(), "approvals": [{
				"entry": {"id": EXTERNAL, "version": "1.0.0"},
				"expected_revision": 0, "enabled": true
			}]}),
		)
		.await;
		assert_eq!(status, 200, "approve: {body}");
		sqlx::query(
			"INSERT INTO subnode_members (subnode_id, agent_id, tenant, agent_version, \
			 added_by_run_id, added_at) VALUES ($1, $2, 'acme', '1.0.0', $3, now())",
		)
		.bind(subnode)
		.bind(EXTERNAL)
		.bind(rig.creator_run)
		.execute(f.store.pool.fixture_driver())
		.await
		.unwrap();
	}
	OpenTask {
		rig,
		subnode,
		thread,
		task,
	}
}

impl OpenTask {
	/// Hand the Task over, and return the HTTP status and body. A direct seat
	/// answers with the status its error has on a route.
	fn hand_over(&self, handover: Handover) -> tokio::task::JoinHandle<(u16, Value)> {
		let (f, app, token) = (
			self.rig.f.clone(),
			self.rig.app.clone(),
			self.rig.token.clone(),
		);
		let (task, node) = (self.task, self.rig.node.to_string());
		let agent = json!({"id":"subnode-second","version":"1.0.0"});
		tokio::spawn(async move {
			match handover {
				Handover::Claim => {
					request(
						&app,
						&token,
						"POST",
						&format!("/api/tasks/{task}/claim"),
						json!({"revision":0,"agent":agent}),
					)
					.await
				}
				Handover::Delegate => {
					request(
						&app,
						&token,
						"POST",
						&format!("/api/tasks/{task}/delegate"),
						json!({"node_id":node,"agent":agent}),
					)
					.await
				}
				Handover::ExternalSeat => {
					use aidash_domain::external_agent as external;
					let authorization = aidash_server::authorization::Authorization {
						pool: f.store.pool.clone(),
					};
					let aidash_server::authorization::identity::Actor::Subject(identity) =
						aidash_server::database::test_root(async |outside| {
							authorization.authenticate(outside, &token).await
						})
						.await
						.unwrap()
					else {
						panic!("a Subject Credential authenticates a subject")
					};
					let seat = external::ExternalAgentSnapshot {
						entry: aidash_domain::registry::EntityRef {
							id: EXTERNAL.into(),
							version: "1.0.0".into(),
						},
						harness: external::Harness::ClaudeCode,
						model: None,
						guidance: None,
						auth_mode: external::ExternalAgentAuthMode::SubscriptionOAuth,
						authorization: external::ExternalAgentAuthorizationBasis::DirectSeat {
							seat_id: "worker".into(),
							topology_revision: 1,
						},
					};
					match aidash_server::authorization::execution::testing::delegate_external(
						&f, &identity, task, &seat,
					)
					.await
					{
						Ok(delegation) => (200, json!(delegation)),
						Err(aidash_server::Error::ForbiddenBecause(_)) => (403, Value::Null),
						Err(error) => (500, json!(format!("{error:?}"))),
					}
				}
			}
		})
	}

	async fn count(&self, sql: &str) -> i64 {
		sqlx::query_scalar(sql)
			.bind(self.task)
			.fetch_one(self.rig.f.store.pool.fixture_driver())
			.await
			.unwrap()
	}

	/// The Task's status, and how many Runs, grants and handover events it has.
	async fn written(&self) -> (String, i64, i64, i64) {
		let status = sqlx::query_scalar("SELECT status FROM tasks WHERE id = $1")
			.bind(self.task)
			.fetch_one(self.rig.f.store.pool.fixture_driver())
			.await
			.unwrap();
		(
			status,
			self.count("SELECT count(*) FROM task_executions WHERE task_id = $1")
				.await,
			self.count("SELECT count(*) FROM authorization_execution WHERE task_id = $1")
				.await,
			self.count(
				"SELECT count(*) FROM events WHERE kind IN ('task.claimed', 'task.delegated') \
				 AND ($1::text = data->>'id' OR $1::text = data->>'task_id')",
			)
			.await,
		)
	}
}

#[rstest::rstest]
#[tokio::test]
async fn a_person_hands_out_a_task_of_an_active_subnode(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
	#[values(Handover::Claim, Handover::Delegate, Handover::ExternalSeat)] handover: Handover,
) {
	// Arrange
	let (f, url, schema) = fixture.runtime.parts();
	let open = open_task(&f, &fixture.application, handover).await;
	assert_eq!(open.written().await, ("OPEN".into(), 0, 0, 0));
	// Act
	let (status, body) = open.hand_over(handover).await.unwrap();
	// Assert
	assert_eq!(status, 200, "{handover:?}: {body}");
	let events = if handover == Handover::Claim { 1 } else { 2 };
	assert_eq!(open.written().await, ("CLAIMED".into(), 1, 1, events));
	let run = open.rig.run_of_task(open.task).await;
	let run = aidash_server::database::test_root(async |outside| {
		f.store.run(outside, &TEST_FIXTURE, run).await
	})
	.await
	.unwrap();
	assert_eq!(run.thread_id, open.thread);
	assert_eq!(subnode_state(&open.rig, open.subnode).await, "active");
	cleanup(f, &url, &schema).await;
}

/// The permission check passes on what it reads without a lock. The claim then
/// waits for the change, sees it, and leaves nothing behind.
#[rstest::rstest]
#[tokio::test]
async fn a_handover_that_waited_for_a_subnode_change_writes_nothing(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
	#[values(Handover::Claim, Handover::Delegate, Handover::ExternalSeat)] handover: Handover,
	#[values(Change::Dissolve, Change::RemoveMember)] change: Change,
) {
	// Arrange
	let (f, url, schema) = fixture.runtime.parts();
	let open = open_task(&f, &fixture.application, handover).await;
	let mut holder = f.store.pool.begin(&TEST_FIXTURE).await.unwrap();
	let pid: i32 = aidash_server::database::native::query_scalar("SELECT pg_backend_pid()")
		.scalar_one(&mut *holder)
		.await
		.unwrap();
	let _: Uuid = lock_order::scalar_one(
		&mut *holder,
		LockResource::Subnodes,
		vec![LockKey::Uuid(open.subnode)],
		LockMode::Update,
		None,
		Query::select()
			.column("id")
			.from("subnodes")
			.and_where(Expr::col("id").eq(Expr::value(open.subnode)))
			.to_owned(),
	)
	.await
	.unwrap();
	match change {
		Change::Dissolve => {
			lock_order::execute_update_for_mode(
				&mut *holder,
				LockResource::Subnodes,
				vec![LockKey::Uuid(open.subnode)],
				LockMode::Update,
				false,
				|update| {
					update
						.value(Alias::new("state"), "dissolved")
						.value_expr(Alias::new("ended_at"), Expr::current_timestamp())
						.value(Alias::new("ended_reason"), "dissolved")
						.and_where(Expr::col("id").eq(Expr::value(open.subnode)));
				},
			)
			.await
			.unwrap();
		}
		Change::RemoveMember => {
			let member = match handover {
				Handover::ExternalSeat => EXTERNAL,
				Handover::Claim | Handover::Delegate => "subnode-second",
			};
			lock_order::execute_delete_for(
				&mut *holder,
				LockResource::SubnodeMembers,
				vec![LockKey::Text(format!("{}:{member}", open.subnode))],
				false,
				|delete| {
					delete
						.and_where(Expr::col("subnode_id").eq(Expr::value(open.subnode)))
						.and_where(Expr::col("agent_id").eq(Expr::value(member)));
				},
			)
			.await
			.unwrap();
		}
	}
	// Act
	let claim = open.hand_over(handover);
	until_waiting(&open.rig, pid, "the claim at the Subnode", |(direct, _)| {
		direct > 0
	})
	.await;
	holder.commit().await.unwrap();
	let (status, body) = claim.await.unwrap();
	// Assert
	assert_eq!(status, 403, "{handover:?} after {change:?}: {body}");
	assert_eq!(open.written().await, ("OPEN".into(), 0, 0, 0));
	cleanup(f, &url, &schema).await;
}

/// The unlocked permission check already refuses an ended Subnode.
#[rstest::rstest]
#[tokio::test]
async fn a_dissolved_subnode_refuses_the_handover_of_its_open_task(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
	#[values(Handover::Claim, Handover::Delegate, Handover::ExternalSeat)] handover: Handover,
) {
	// Arrange
	let (f, url, schema) = fixture.runtime.parts();
	let open = open_task(&f, &fixture.application, handover).await;
	let (status, body) = start_end(&open.rig, Ending::Dissolve, open.subnode)
		.await
		.unwrap();
	assert_eq!(status, 200, "dissolve: {body}");
	let before = open.written().await;
	// Act
	let (status, body) = open.hand_over(handover).await.unwrap();
	// Assert
	assert_ne!(status, 200, "{body}");
	assert_ne!(status, 500, "{body}");
	assert_eq!(open.written().await, before);
	cleanup(f, &url, &schema).await;
}
