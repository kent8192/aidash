//! The boundary between a Subnode's Thread and the Thread of the Run that
//! created it, in both directions (#750, #755, ADR 0110).
//!
//! The creator here starts from a conversation, and agents hold what a Tenant's
//! members hold, not the fixture's `*`.
use super::*;
use aidash_server::database::test_root;
use common::native_application as fixture;

const MEMBERS: [&str; 3] = ["subnode-leader", "subnode-second", "delegate-target"];

impl SubnodeRig {
	/// Like [`SubnodeRig::new`], with the creator started from a conversation
	/// under a policy that gives agents what members hold.
	async fn from_conversation(
		f: &aidash_server::federation::Federation,
		app: &common::TestApplication,
	) -> Self {
		Self::conversation(f, app, false).await
	}

	pub(super) async fn conversation(
		f: &aidash_server::federation::Federation,
		app: &common::TestApplication,
		files: bool,
	) -> Self {
		let (mut policy, token, node, task_id) =
			Self::register(f, app, &MEMBERS, true, files, "http://127.0.0.1:9").await;
		policy["policies"][0]["actions"] = json!(aidash_domain::identity::tenancy::MEMBER_ACTIONS);
		set_policy(f, app, &policy).await;
		// The bootstrap Node conversation has an unassigned Task. Claim it
		// under the member policy, which includes the Subnode operations.
		Self::claim_registered(f, app, policy, token, node, task_id).await
	}

	/// Run a tool call that is expected to succeed.
	pub(super) async fn call(
		&self,
		run: Uuid,
		name: &str,
		arguments: Value,
		call_id: &str,
	) -> Value {
		let result = self.call_result(run, name, arguments, call_id).await;
		assert!(result.get("error").is_none(), "{call_id}: {result}");
		result
	}

	/// Select `run` and wait for its tool result. The other Runs stay paused.
	async fn call_result(&self, run: Uuid, name: &str, arguments: Value, call_id: &str) -> Value {
		let mut tx = self
			.f
			.store
			.pool
			.begin(&aidash_application::tenancy::TEST_FIXTURE)
			.await
			.unwrap();
		aidash_server::database::lock_order::execute_update_for_mode(
			tx.as_mut(),
			aidash_server::database::lock_order::LockResource::TaskExecutions,
			vec![aidash_server::database::lock_order::LockKey::All],
			aidash_server::database::lock_order::LockMode::Update,
			true,
			|update| {
				update
					.value_expr(
						reinhardt::query::Alias::new("control"),
						reinhardt::query::Expr::cust_with_values(
							"CASE WHEN id = ? THEN 'ACTIVE' ELSE 'PAUSED' END",
							[reinhardt::query::Expr::value(run)],
						),
					)
					.value_expr(
						reinhardt::query::Alias::new("control_source"),
						reinhardt::query::Expr::cust_with_values(
							"CASE WHEN control IS DISTINCT FROM (CASE WHEN id = ? THEN 'ACTIVE' ELSE 'PAUSED' END) THEN 'system' ELSE control_source END",
							[reinhardt::query::Expr::value(run)],
						),
					)
					.value_expr(
						reinhardt::query::Alias::new("control_revision"),
						reinhardt::query::Expr::cust_with_values(
							"CASE WHEN control IS DISTINCT FROM (CASE WHEN id = ? THEN 'ACTIVE' ELSE 'PAUSED' END) THEN control_revision + 1 ELSE control_revision END",
							[reinhardt::query::Expr::value(run)],
						),
					)
					.and_where(reinhardt::query::Expr::col("control").is_in(["ACTIVE", "PAUSED"]));
			},
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
		assert!(
			self.script(run, name, arguments, call_id).await,
			"{call_id}: the worker took no step"
		);
		// A Run that was cancelled may have taken that step to finish.
		let harness = Harness {
			federation: self.f.clone(),
		};
		for _ in 0..4 {
			let current = aidash_server::database::test_root(async |outside| {
				self.f.store.run(outside, &TEST_FIXTURE, run).await
			})
			.await
			.unwrap();
			if current.control == aidash_domain::RunControl::Paused
				|| self.result_of(run, call_id).await.is_some()
			{
				break;
			}
			harness.worker_once().await.unwrap();
		}
		match self.result_of(run, call_id).await {
			Some(result) => result,
			None => {
				let stopped = aidash_server::database::test_root(async |outside| {
					self.f.store.run(outside, &TEST_FIXTURE, run).await
				})
				.await
				.unwrap();
				panic!(
					"{call_id} has no result: control {:?}, error {:?}",
					stopped.control, stopped.causes
				)
			}
		}
	}

	/// Read the Run's own Task, as a Run started from a conversation does before
	/// it does anything else. This records a read in its own Thread.
	async fn read_own_task(&self, run: Uuid) {
		let task = aidash_server::database::test_root(async |outside| {
			self.f.store.run(outside, &TEST_FIXTURE, run).await
		})
		.await
		.unwrap()
		.task_id;
		self.call(
			run,
			"thread_read",
			json!({"kind":"task","id":task}),
			&format!("read-own-task-{run}"),
		)
		.await;
	}

	/// Create a Subnode led by `subnode-leader` and give it a Task. Returns its
	/// id, its Thread, the Task and the leader's Run.
	pub(super) async fn subnode_with_task(&self) -> (Value, Uuid, Uuid, Uuid) {
		self.subnode_with_tools(&SUBNODE_TOOLS).await
	}

	pub(super) async fn subnode_with_tools(&self, tools: &[&str]) -> (Value, Uuid, Uuid, Uuid) {
		let created = self
			.call(
				self.creator_run,
				"subnode_create",
				json!({
					"leader":"subnode-leader@1.0.0",
					"members":["subnode-leader@1.0.0","subnode-second@1.0.0"],
					"allowance":{"tools":tools,"secrets":[]},
					"title":"Investigation",
				}),
				"create-subnode",
			)
			.await;
		let thread = Uuid::parse_str(created["thread_id"].as_str().unwrap()).unwrap();
		let given = self
			.call(
				self.creator_run,
				"subnode_task",
				json!({"subnode_id":created["subnode_id"],"title":"Member work","request":"Find evidence"}),
				"subnode-task",
			)
			.await;
		let task = Uuid::parse_str(given["task_id"].as_str().unwrap()).unwrap();
		(
			created["subnode_id"].clone(),
			thread,
			task,
			self.run_of_task(task).await,
		)
	}

	pub(super) async fn run_of_task(&self, task: Uuid) -> Uuid {
		aidash_server::database::test_root(async |outside| {
			self.f.store.runs(outside, &TEST_FIXTURE).await
		})
		.await
		.unwrap()
		.into_iter()
		.find(|run| run.task_id == task)
		.expect("the Task's Run was admitted")
		.id
	}

	pub(super) async fn create_task(&self, run: Uuid, title: &str, dependencies: &[Uuid]) -> Uuid {
		let created = self
			.call(
				run,
				"task_create",
				json!({"title":title,"description":"Delegated work","dependencies":dependencies}),
				&format!("create-{title}"),
			)
			.await;
		Uuid::parse_str(
			created["id"]
				.as_str()
				.unwrap_or_else(|| panic!("{created}")),
		)
		.unwrap()
	}

	/// Delegate `task` from `run` and return the new Run.
	pub(super) async fn delegate(&self, run: Uuid, task: Uuid, agent: &str) -> Uuid {
		self.call(
			run,
			"task_delegate",
			json!({"task_id":task,"node_id":self.node.to_string(),"agent":{"id":agent,"version":"1.0.0"}}),
			&format!("delegate-{task}"),
		)
		.await;
		self.run_of_task(task).await
	}
}

async fn set_policy(
	f: &aidash_server::federation::Federation,
	app: &common::TestApplication,
	policy: &Value,
) {
	let revision: i64 =
		sqlx::query_scalar("SELECT revision FROM authorization_bundles WHERE tenant = 'acme'")
			.fetch_one(f.store.pool.fixture_driver())
			.await
			.unwrap();
	let (status, body) = request(
		app,
		&common::administrator_token(&f.store.pool).await,
		"POST",
		"/api/authorization/acme",
		json!({"expected_revision":revision,"bundle":policy}),
	)
	.await;
	assert_eq!(status, 200, "policy: {body}");
}

#[rstest::rstest]
#[tokio::test]
async fn subnode_task_persists_journal_handover_and_records_creator_read(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let rig = SubnodeRig::from_conversation(&f, &fixture.application).await;
	rig.read_own_task(rig.creator_run).await;
	let created = rig
		.call(
			rig.creator_run,
			"subnode_create",
			json!({
				"leader":"subnode-leader@1.0.0", "members":["subnode-leader@1.0.0"],
				"allowance":{"tools":SUBNODE_TOOLS,"secrets":[]}
			}),
			"create-range-subnode",
		)
		.await;
	let seq: i64 = sqlx::query_scalar("SELECT MIN(seq) FROM run_context_events WHERE run_id = $1")
		.bind(rig.creator_run)
		.fetch_one(f.store.pool.fixture_driver())
		.await
		.unwrap();
	assert!(
		rig.script(
			rig.creator_run,
			"subnode_task",
			json!({
				"subnode_id":created["subnode_id"], "title":"Outside", "request":"Find evidence",
				"journal_range":{"from_seq":i64::MAX,"through_seq":i64::MAX}
			}),
			"outside-range"
		)
		.await
	);
	let rejected = rig
		.result_of(rig.creator_run, "outside-range")
		.await
		.expect("range rejection reaches the model");
	assert!(rejected.get("error").is_some(), "{rejected}");
	let outside_tasks: i64 =
		sqlx::query_scalar("SELECT COUNT(*) FROM tasks WHERE title = 'Outside'")
			.fetch_one(f.store.pool.fixture_driver())
			.await
			.unwrap();
	assert_eq!(outside_tasks, 0);
	let range = json!({"from_seq":seq,"through_seq":seq});
	let given = rig.call(rig.creator_run, "subnode_task", json!({
		"subnode_id":created["subnode_id"], "title":"Search", "request":"Find evidence", "journal_range":range
	}), "give-range").await;
	let task: Uuid = given["task_id"].as_str().unwrap().parse().unwrap();
	let saved: Value = sqlx::query_scalar("SELECT journal_range FROM tasks WHERE id = $1")
		.bind(task)
		.fetch_one(f.store.pool.fixture_driver())
		.await
		.unwrap();
	assert_eq!(saved, range);
	let recorded: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM authorization_run_reads WHERE run_id = $1 AND resource_kind = 'run' AND resource_id = $1)")
		.bind(rig.creator_run).fetch_one(f.store.pool.fixture_driver()).await.unwrap();
	assert!(recorded);
	let next = rig.create_task(rig.creator_run, "after-range", &[]).await;
	rig.delegate(rig.creator_run, next, "delegate-target").await;
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn subnode_member_can_export_only_the_handed_creator_range(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	use aidash_application::ports::journal_export::JournalSource;
	let (f, url, schema) = fixture.runtime.parts();
	let mut rig = SubnodeRig::from_conversation(&f, &fixture.application).await;
	rig.read_own_task(rig.creator_run).await;
	let created = rig
		.call(
			rig.creator_run,
			"subnode_create",
			json!({
				"leader":"subnode-leader@1.0.0", "members":["subnode-leader@1.0.0", "subnode-second@1.0.0"],
				"allowance":{"tools":SUBNODE_TOOLS,"secrets":[]}
			}),
			"create-range-subnode",
		)
		.await;
	let seq: i64 = sqlx::query_scalar("SELECT MIN(seq) FROM run_context_events WHERE run_id = $1")
		.bind(rig.creator_run)
		.fetch_one(f.store.pool.fixture_driver())
		.await
		.unwrap();
	let given = rig
		.call(
			rig.creator_run,
			"subnode_task",
			json!({
				"subnode_id":created["subnode_id"], "title":"Search", "request":"Find evidence",
				"journal_range":{"from_seq":seq,"through_seq":seq}
			}),
			"give-range",
		)
		.await;
	let task: Uuid = given["task_id"].as_str().unwrap().parse().unwrap();
	let member = rig.run_of_task(task).await;
	let mut policy = rig.policy.clone();
	let member_subject =
		aidash_domain::agent_subject(&rig.node.to_string(), "subnode-leader", "1.0.0");
	policy["policies"].as_array_mut().unwrap().push(json!({
		"id":"deny-member-creator-run", "effect":"deny", "subjects":{"ids":[member_subject]},
		"actions":["run.read"], "resources":{"kinds":["run"],"ids":[rig.creator_run]}
	}));
	set_policy(&f, &fixture.application, &policy).await;
	let seq = seq as u64;
	let lines = test_root(async |outside| {
		f.store
			.export(
				outside,
				&TEST_FIXTURE,
				member,
				rig.creator_run,
				Some((seq, seq)),
			)
			.await
	})
	.await
	.unwrap();
	assert_eq!(lines.len(), 1);
	assert_eq!(lines[0].seq, seq);
	let from_tool = rig
		.call(
			member,
			"journal_read",
			json!({
				"run_id":rig.creator_run,"from_seq":seq,"through_seq":seq
			}),
			"member-journal-read",
		)
		.await;
	let delivered: Value =
		serde_json::from_str(from_tool["text"].as_str().unwrap().trim()).unwrap();
	assert_eq!(delivered["seq"], seq);
	// Exercise Journal Query with a Runner protocol peer and inspect its upload.
	let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
	let recorded = requests.clone();
	let mut profile = (*rig.f.store.capabilities.0).clone();
	let health = json!({"protocol":"aidash-runner/1","verified":true,"python_verified":true,
		"image":"fixture@sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
		"runtime_class":"fixture","instance":"00000000-0000-0000-0000-000000000001","probe":{"resources":{
		"cpu":profile.cpu,"memory_bytes":profile.memory_bytes,"swap_bytes":0,"processes":profile.processes,
		"working_bytes":profile.working_bytes,"temporary_bytes":profile.temporary_bytes}}});
	let router = reinhardt::ServerRouter::new().handler("/{*rest}", upstream_fixtures::any_handler(move |request: reinhardt::Request| {
		let path = request.uri.path().to_owned();
		let body = request.json::<Value>().unwrap_or(Value::Null);
		let mut calls = recorded.lock().unwrap();
		calls.push(json!({"path":path,"body":body}));
		let response = if path == "/v1/health" { health.clone() }
		else if path == "/v2/journal-eval/sessions" { json!({"session_id":Uuid::new_v4(),"instance":health["instance"],"run_id":body["run_id"]}) }
		else if path.ends_with("/query") {
			json!({"profile":"journal_eval","operation_id":body["operation_id"],"termination_confirmed":false,"acknowledged":false,"result_digest":"proof","status":"completed","writer_frozen":true,"stdout":body["chunk"]["data"],"truncated":false})
		} else if path.ends_with("/ack") { json!({"acknowledged":true}) }
		else if path.ends_with("/stop") { json!({"termination_confirmed":true}) }
		else { panic!("unexpected Runner request: {path}") };
		async move { reinhardt::Response::ok().with_json(&response).unwrap() }
	}));
	let runner = upstream_fixtures::upstream(std::sync::Arc::new(router)).await;
	profile.admission = true;
	profile.runner = Some(
		serde_json::from_value(json!({"endpoint":runner.url,
		"image":"fixture@sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
		"runtime_class":"fixture","namespace":"fixture"}))
		.unwrap(),
	);
	let (runtime, _tls) = common::runner_stub(profile).await;
	rig.f.store.capabilities = runtime;
	let queried = rig
		.call(
			member,
			"journal_query",
			json!({"run_id":rig.creator_run,"code":"journal()",
		"journal_range":{"from_seq":seq,"through_seq":seq}}),
			"member-journal-query",
		)
		.await;
	let line: Value = serde_json::from_str(queried["stdout"].as_str().unwrap().trim()).unwrap();
	assert_eq!(line["seq"], seq);
	let child_task = rig.create_task(member, "handed-child", &[]).await;
	let child = rig.delegate(member, child_task, "subnode-second").await;
	let child_lines = aidash_server::database::test_root(async |outside| {
		f.store
			.export(
				outside,
				&TEST_FIXTURE,
				child,
				rig.creator_run,
				Some((seq, seq)),
			)
			.await
	})
	.await
	.unwrap();
	assert_eq!(child_lines[0].seq, seq);
	assert!(
		test_root(async |outside| f
			.store
			.export(outside, &TEST_FIXTURE, member, rig.creator_run, None)
			.await)
		.await
		.is_err()
	);
	assert!(
		test_root(async |outside| f
			.store
			.export(
				outside,
				&TEST_FIXTURE,
				member,
				rig.creator_run,
				Some((seq, seq + 1))
			)
			.await)
		.await
		.is_err()
	);
	assert!(
		aidash_server::database::test_root(async |outside| JournalSource::snapshot(
			&f.store,
			outside,
			&TEST_FIXTURE,
			member,
			rig.creator_run,
			Some((seq, seq + 1))
		)
		.await)
		.await
		.is_err()
	);
	assert!(
		test_root(async |outside| f
			.store
			.export(
				outside,
				&TEST_FIXTURE,
				member,
				Uuid::new_v4(),
				Some((seq, seq))
			)
			.await)
		.await
		.is_err()
	);
	assert!(
		test_root(async |outside| f
			.store
			.export(outside, &TEST_FIXTURE, member, member, None)
			.await)
		.await
		.is_ok()
	);
	let no_range = rig
		.call(
			rig.creator_run,
			"subnode_task",
			json!({
				"subnode_id":created["subnode_id"], "title":"Other", "request":"Do other work"
			}),
			"other-task",
		)
		.await;
	let other_task: Uuid = no_range["task_id"].as_str().unwrap().parse().unwrap();
	let other = rig.run_of_task(other_task).await;
	assert!(
		test_root(async |outside| f
			.store
			.export(
				outside,
				&TEST_FIXTURE,
				other,
				rig.creator_run,
				Some((seq, seq))
			)
			.await)
		.await
		.is_err()
	);
	assert!(
		test_root(async |outside| f
			.store
			.export(outside, &TEST_FIXTURE, member, other, Some((seq, seq)))
			.await)
		.await
		.is_err()
	);
	let uploads_before = requests
		.lock()
		.unwrap()
		.iter()
		.filter(|call| {
			call["path"]
				.as_str()
				.is_some_and(|path| path.ends_with("/query"))
		})
		.count();
	let mut tx = f
		.store
		.pool
		.begin(&aidash_application::tenancy::TEST_FIXTURE)
		.await
		.unwrap();
	aidash_server::database::lock_order::execute_update_for_mode(
		tx.as_mut(),
		aidash_server::database::lock_order::LockResource::TaskExecutions,
		vec![aidash_server::database::lock_order::LockKey::All],
		aidash_server::database::lock_order::LockMode::Update,
		true,
		|update| {
			update
				.value_expr(
					reinhardt::query::Alias::new("control"),
					reinhardt::query::Expr::cust_with_values(
						"CASE WHEN id = ? THEN 'ACTIVE' ELSE 'PAUSED' END",
						[reinhardt::query::Expr::value(member)],
					),
				)
				.value_expr(
					reinhardt::query::Alias::new("control_source"),
					reinhardt::query::Expr::cust_with_values(
						"CASE WHEN control IS DISTINCT FROM (CASE WHEN id = ? THEN 'ACTIVE' ELSE 'PAUSED' END) THEN 'system' ELSE control_source END",
						[reinhardt::query::Expr::value(member)],
					),
				)
				.value_expr(
					reinhardt::query::Alias::new("control_revision"),
					reinhardt::query::Expr::cust_with_values(
						"CASE WHEN control IS DISTINCT FROM (CASE WHEN id = ? THEN 'ACTIVE' ELSE 'PAUSED' END) THEN control_revision + 1 ELSE control_revision END",
						[reinhardt::query::Expr::value(member)],
					),
				)
				.and_where(reinhardt::query::Expr::col("control").is_in(["ACTIVE", "PAUSED"]));
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	assert!(
		rig.script(
			member,
			"journal_query",
			json!({"run_id":rig.creator_run,"code":"journal()",
		"journal_range":{"from_seq":seq,"through_seq":seq+1}}),
			"outside-query"
		)
		.await
	);
	let result = rig.result_of(member, "outside-query").await;
	let paused = aidash_server::database::test_root(async |outside| {
		f.store.run(outside, &TEST_FIXTURE, member).await
	})
	.await
	.unwrap()
	.control
		== aidash_domain::RunControl::Paused;
	assert!(
		paused
			|| result
				.as_ref()
				.is_some_and(|result| result.get("error").is_some())
	);
	let uploads_after = requests
		.lock()
		.unwrap()
		.iter()
		.filter(|call| {
			call["path"]
				.as_str()
				.is_some_and(|path| path.ends_with("/query"))
		})
		.count();
	assert_eq!(
		uploads_after, uploads_before,
		"an out-of-range query must not upload a Journal"
	);
	cleanup(f, &url, &schema).await;
}

/// #755: `subnode_task` records a read in the Subnode's Thread, and the next
/// delegation checks that read under an authority that names only the creator's
/// Thread.
#[rstest::rstest]
#[tokio::test]
async fn creator_delegates_after_giving_its_subnode_a_task(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let rig = SubnodeRig::from_conversation(&f, &fixture.application).await;
	rig.read_own_task(rig.creator_run).await;
	rig.subnode_with_task().await;
	let first = rig.create_task(rig.creator_run, "first", &[]).await;
	rig.delegate(rig.creator_run, first, "delegate-target")
		.await;
	// A dependency on the creator's own output walks the same reads.
	rig.create_task(rig.creator_run, "second", &[first]).await;
	cleanup(f, &url, &schema).await;
}

/// ADR 0010 lets calls of one step share an authority, so the Subnode's Task and
/// the delegation can arrive together.
#[rstest::rstest]
#[tokio::test]
async fn creator_delegates_in_the_same_step_as_giving_its_subnode_a_task(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let rig = SubnodeRig::from_conversation(&f, &fixture.application).await;
	rig.read_own_task(rig.creator_run).await;
	let created = rig
		.call(
			rig.creator_run,
			"subnode_create",
			json!({"leader":"subnode-leader@1.0.0","members":["subnode-leader@1.0.0"],"allowance":{"tools":SUBNODE_TOOLS,"secrets":[]}}),
			"create-subnode",
		)
		.await;
	let task = rig.create_task(rig.creator_run, "together", &[]).await;
	let response = json!({"text":"","tool_calls":[
		{"id":"give","name":"subnode_task","arguments":{"subnode_id":created["subnode_id"],"title":"Member work","request":"Find evidence"}},
		{"id":"hand","name":"task_delegate","arguments":{"task_id":task,"node_id":rig.node.to_string(),"agent":{"id":"delegate-target","version":"1.0.0"}}},
	],"input_tokens":0,"output_tokens":0});
	rig.epoch.set(rig.epoch.get() + 1);
	let pending = common::tool_pending(
		json!({"response":response,"response_epoch":rig.epoch.get(),"cursor":0,"request_window":120000,"request_tokens":0}),
	);
	let mut tx = f
		.store
		.pool
		.begin(&aidash_application::tenancy::TEST_FIXTURE)
		.await
		.unwrap();
	aidash_server::database::lock_order::execute_update_for_mode(
		tx.as_mut(),
		aidash_server::database::lock_order::LockResource::TaskExecutions,
		vec![aidash_server::database::lock_order::LockKey::Uuid(
			rig.creator_run,
		)],
		aidash_server::database::lock_order::LockMode::Update,
		true,
		|update| {
			update
				.value(reinhardt::query::Alias::new("phase"), "TOOL_CALL")
				.value(reinhardt::query::Alias::new("pending"), pending)
				.and_where(
					reinhardt::query::Expr::col("id")
						.eq(reinhardt::query::Expr::value(rig.creator_run)),
				);
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	let harness = Harness {
		federation: f.clone(),
	};
	// The leader's Run appears after the first call: keep it from taking a step.
	for _ in 0..4 {
		harness.worker_once().await.unwrap();
		let mut tx = f
			.store
			.pool
			.begin(&aidash_application::tenancy::TEST_FIXTURE)
			.await
			.unwrap();
		aidash_server::database::lock_order::execute_update_for_mode(
			tx.as_mut(),
			aidash_server::database::lock_order::LockResource::TaskExecutions,
			vec![aidash_server::database::lock_order::LockKey::All],
			aidash_server::database::lock_order::LockMode::Update,
			true,
			|update| {
				update
					.value(reinhardt::query::Alias::new("control"), "PAUSED")
					.value_expr(
						reinhardt::query::Alias::new("control_source"),
						reinhardt::query::Expr::cust("CASE WHEN control IS DISTINCT FROM 'PAUSED' THEN 'system' ELSE control_source END"),
					)
					.value_expr(
						reinhardt::query::Alias::new("control_revision"),
						reinhardt::query::Expr::cust("CASE WHEN control IS DISTINCT FROM 'PAUSED' THEN control_revision + 1 ELSE control_revision END"),
					)
					.and_where(
						reinhardt::query::Expr::col("id")
							.ne(reinhardt::query::Expr::value(rig.creator_run)),
					)
					.and_where(
						reinhardt::query::Expr::col("control")
							.eq(reinhardt::query::Expr::value("ACTIVE")),
					);
			},
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
		if rig.result_of(rig.creator_run, "hand").await.is_some() {
			break;
		}
	}
	let stopped = aidash_server::database::test_root(async |outside| {
		f.store.run(outside, &TEST_FIXTURE, rig.creator_run).await
	})
	.await
	.unwrap();
	for call in ["give", "hand"] {
		let result = rig
			.result_of(rig.creator_run, call)
			.await
			.unwrap_or_else(|| {
				panic!(
					"{call} has no result: control {:?}, error {:?}",
					stopped.control, stopped.causes
				)
			});
		assert!(result.get("error").is_none(), "{call}: {result}");
	}
	cleanup(f, &url, &schema).await;
}

/// ADR 0110 keeps a Subnode's Thread with the creator's records once it ends.
#[rstest::rstest]
#[tokio::test]
async fn creator_delegates_after_its_subnode_ended(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let rig = SubnodeRig::from_conversation(&f, &fixture.application).await;
	rig.read_own_task(rig.creator_run).await;
	let (subnode, ..) = rig.subnode_with_task().await;
	rig.call(
		rig.creator_run,
		"delete_subnode",
		json!({"subnode_id":subnode}),
		"dissolve",
	)
	.await;
	let task = rig.create_task(rig.creator_run, "after", &[]).await;
	rig.delegate(rig.creator_run, task, "delegate-target").await;
	cleanup(f, &url, &schema).await;
}

/// A Run the creator delegated to reads a Task the creator produced, so its
/// checks walk the creator's reads too. It still cannot read the Subnode's
/// Thread itself.
#[rstest::rstest]
#[tokio::test]
async fn run_the_creator_delegated_to_passes_the_check_but_cannot_read_the_subnode(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let rig = SubnodeRig::from_conversation(&f, &fixture.application).await;
	rig.read_own_task(rig.creator_run).await;
	let helper_task = rig.create_task(rig.creator_run, "helper", &[]).await;
	let helper = rig
		.delegate(rig.creator_run, helper_task, "delegate-target")
		.await;
	let (_, thread, root, _) = rig.subnode_with_task().await;
	rig.read_own_task(helper).await;
	let task = rig.create_task(helper, "from-helper", &[]).await;
	rig.delegate(helper, task, "subnode-second").await;
	let (status, body) = request(
		&rig.app,
		&rig.token,
		"GET",
		&format!("/api/tasks/{helper_task}/executions"),
		Value::Null,
	)
	.await;
	assert_eq!(status, 200, "the owner reads the helper's Task: {body}");
	let result = rig
		.call_result(
			helper,
			"thread_read",
			json!({"thread_id":thread,"kind":"task","id":root}),
			"helper-names-subnode",
		)
		.await;
	assert_eq!(result["status"], "rejected", "{result}");
	assert_eq!(result["error"]["code"], "record_outside_thread", "{result}");
	assert_eq!(
		result["error"]["quotes"][0]["text"],
		format!("task {root}"),
		"{result}"
	);

	let run = aidash_server::database::test_root(async |outside| {
		f.store.run(outside, &TEST_FIXTURE, helper).await
	})
	.await
	.unwrap();
	assert_eq!(run.control, aidash_domain::RunControl::Active);
	assert!(run.recovery.paused_call.is_none());
	cleanup(f, &url, &schema).await;
}

/// #750: the Task a creator gives a Subnode reaches its members, although they
/// cannot read what the creator had read.
#[rstest::rstest]
#[tokio::test]
async fn member_creates_and_delegates_tasks_when_its_creator_has_read_its_own_thread(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let rig = SubnodeRig::from_conversation(&f, &fixture.application).await;
	rig.read_own_task(rig.creator_run).await;
	let (.., leader) = rig.subnode_with_task().await;
	rig.read_own_task(leader).await;
	let task = rig.create_task(leader, "member-task", &[]).await;
	let member = rig.delegate(leader, task, "subnode-second").await;
	rig.read_own_task(member).await;
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn subnode_runs_cannot_delegate_to_a_federation_peer(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let rig = SubnodeRig::from_conversation(&f, &fixture.application).await;
	let mut policy = rig.policy.clone();
	policy["policies"].as_array_mut().unwrap().push(json!({
		"id":"register-peer",
		"effect":"allow",
		"subjects":{"ids":["alice"]},
		"actions":["node_registration.update"],
		"resources":{"kinds":["node_registration"]}
	}));
	set_policy(&f, &rig.app, &policy).await;
	let peer = common::register_source(&f, &rig.app, "aidash://subnode-peer", "acme").await;
	let target = peer.address();
	policy["policies"].as_array_mut().unwrap().push(json!({
		"id":"allow-peer-execution",
		"effect":"allow",
		"subjects":{"any":true},
		"actions":["federation.execute"],
		"resources":{"kinds":["node"],"ids":[target]}
	}));
	set_policy(&f, &rig.app, &policy).await;
	let (.., leader) = rig.subnode_with_task().await;
	let member_task = rig.create_task(leader, "Work for member", &[]).await;
	let member = rig.delegate(leader, member_task, "subnode-second").await;

	let mut outcomes = Vec::new();
	for (role, run) in [("leader", leader), ("member", member)] {
		let task = rig.create_task(run, role, &[]).await;
		let result = rig
			.call_result(
				run,
				"task_delegate",
				json!({"task_id":task,"node_id":target,"agent":{"id":"research","version":"1.0.0"}}),
				"delegate-to-peer",
			)
			.await;
		let saved = aidash_server::database::test_root(async |outside| {
			f.store.run(outside, &TEST_FIXTURE, run).await
		})
		.await
		.unwrap();
		let reasons: Vec<String> = sqlx::query_scalar(
			"SELECT decision->>'reason' FROM authorization_decisions
			 WHERE run_id = $1 AND action = 'federation.execute' AND resource_id = $2
			   AND decision->>'allowed' = 'false'",
		)
		.bind(run)
		.bind(&target)
		.fetch_all(f.store.pool.fixture_driver())
		.await
		.unwrap();
		let grant: bool = sqlx::query_scalar(
			"SELECT EXISTS (SELECT 1 FROM authorization_remote_grants WHERE task_id = $1)",
		)
		.bind(task)
		.fetch_one(f.store.pool.fixture_driver())
		.await
		.unwrap();
		outcomes.push((role, saved.control, result, reasons, grant));
	}
	cleanup(f, &url, &schema).await;
	assert!(
		outcomes.iter().all(|(_, control, result, reasons, grant)| {
			*control == aidash_domain::RunControl::Active
				&& result["error"].to_string().contains(
					"Subnode members can delegate Tasks only to members of their own Subnode",
				) && reasons.iter().any(|reason| reason == "subnode_delegation")
				&& !grant
		}),
		"{outcomes:#?}"
	);
}

/// Only a Run inside the Subnode skips the creator's reads: a person who may not
/// read the creator's conversation stays refused on the Task it gave the Subnode.
#[rstest::rstest]
#[tokio::test]
async fn person_who_cannot_read_the_creators_records_stays_refused_on_the_subnodes_task(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let rig = SubnodeRig::from_conversation(&f, &fixture.application).await;
	rig.read_own_task(rig.creator_run).await;
	let (_, _, root, _) = rig.subnode_with_task().await;
	let creator_task = aidash_server::database::test_root(async |outside| {
		f.store.run(outside, &TEST_FIXTURE, rig.creator_run).await
	})
	.await
	.unwrap()
	.task_id;
	let mut policy = rig.policy.clone();
	policy["subjects"]["bob"] = json!({"kind":"user"});
	policy["policies"].as_array_mut().unwrap().push(json!({
		"id":"bob-cannot-read-what-the-creator-read",
		"effect":"deny",
		"subjects":{"ids":["bob"]},
		"actions":["task.read"],
		"resources":{"kinds":["task"],"ids":[creator_task]},
	}));
	set_policy(&f, &rig.app, &policy).await;
	let credential = common::issued_credential(&f.store, "acme", "bob").await;
	let bob = credential["token"].as_str().unwrap();
	let (status, body) = request(
		&rig.app,
		&rig.token,
		"GET",
		&format!("/api/tasks/{root}/executions"),
		Value::Null,
	)
	.await;
	assert_eq!(status, 200, "the owner reads the Subnode's Task: {body}");
	let (status, body) = request(
		&rig.app,
		bob,
		"GET",
		&format!("/api/tasks/{root}/executions"),
		Value::Null,
	)
	.await;
	assert_eq!(status, 403, "bob: {body}");
	cleanup(f, &url, &schema).await;
}

/// Access to what the creator read is withdrawn after it gave the Subnode a
/// Task. Members never checked that read, so they keep working, while the creator
/// and people lose sight of the Task. Returns the Subnode and a member's Run.
async fn withdraw_what_the_creator_read(rig: &SubnodeRig) -> (Value, Uuid) {
	let creator = rig.creator_run;
	rig.read_own_task(creator).await;
	rig.call(creator, "agent_discover", json!({}), "creator-discovers")
		.await;
	let (subnode, thread, root, leader) = rig.subnode_with_task().await;
	let mut policy = rig.policy.clone();
	policy["subjects"]["carol"] = json!({"kind":"user"});
	set_policy(&rig.f, &rig.app, &policy).await;
	let credential = common::issued_credential(&rig.f.store, "acme", "carol").await;
	let carol = credential["token"].as_str().unwrap();
	let runs = format!("/api/tasks/{root}/executions");
	let (status, body) = request(&rig.app, carol, "GET", &runs, Value::Null).await;
	assert_eq!(status, 200, "carol before the withdrawal: {body}");
	// Catalog Approval governs use, not read dependencies (#769). Deny the
	// discovered definition instead to withdraw the creator's read.
	policy["policies"].as_array_mut().unwrap().push(json!({
		"id":"hide-discovered-agent", "effect":"deny", "subjects":{"any":true},
		"actions":["registry.read"], "resources":{"kinds":["agent"],"ids":["delegate-target"]},
	}));
	set_policy(&rig.f, &rig.app, &policy).await;
	let (status, body) = request(&rig.app, carol, "GET", &runs, Value::Null).await;
	assert_eq!(status, 403, "carol after the withdrawal: {body}");
	rig.set_run_control(leader, "PAUSED").await;
	rig.set_run_control(creator, "ACTIVE").await;
	rig.script(
		creator,
		"thread_read",
		json!({"thread_id":thread,"kind":"task","id":root}),
		"creator-after-withdrawal",
	)
	.await;
	assert!(
		rig.result_of(creator, "creator-after-withdrawal")
			.await
			.is_none(),
		"the creator lost sight of the Task"
	);
	rig.read_own_task(leader).await;
	let task = rig.create_task(leader, "after-withdrawal", &[]).await;
	let member = rig.delegate(leader, task, "subnode-second").await;
	rig.read_own_task(member).await;
	(subnode, member)
}

/// A person stops those members by dissolving the Subnode.
#[rstest::rstest]
#[tokio::test]
async fn dissolving_the_subnode_stops_members_that_outlived_the_creators_read(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let rig = SubnodeRig::from_conversation(&f, &fixture.application).await;
	let (subnode, member) = withdraw_what_the_creator_read(&rig).await;
	let (status, body) = request(
		&rig.app,
		&rig.token,
		"POST",
		&format!("/api/subnodes/{}/dissolve", subnode.as_str().unwrap()),
		json!({}),
	)
	.await;
	assert_eq!(status, 200, "dissolve: {body}");
	let stopped = aidash_server::database::test_root(async |outside| {
		f.store.run(outside, &TEST_FIXTURE, member).await
	})
	.await
	.unwrap();
	assert_eq!(stopped.control, aidash_domain::RunControl::Cancelled);
	cleanup(f, &url, &schema).await;
}

/// A person stops those members by cancelling the creating Run. `/control` still
/// refuses this until #753, so this uses `/management`.
#[rstest::rstest]
#[tokio::test]
async fn cancelling_the_creator_stops_members_that_outlived_its_read(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let rig = SubnodeRig::from_conversation(&f, &fixture.application).await;
	let (_, member) = withdraw_what_the_creator_read(&rig).await;
	let (status, body) = request(
		&rig.app,
		&rig.token,
		"POST",
		&format!("/api/executions/{}/management", rig.creator_run),
		json!({"action":"cancel"}),
	)
	.await;
	assert_eq!(status, 200, "cancel: {body}");
	let stopped = aidash_server::database::test_root(async |outside| {
		f.store.run(outside, &TEST_FIXTURE, member).await
	})
	.await
	.unwrap();
	assert_eq!(stopped.control, aidash_domain::RunControl::Cancelled);
	cleanup(f, &url, &schema).await;
}

/// What a creator is there for: it reads a member's output, and then hands more
/// work on.
async fn creator_reads_a_members_output_and_then_delegates(
	f: aidash_server::federation::Federation,
	app: &common::TestApplication,
	member_discovers: bool,
) {
	let rig = SubnodeRig::from_conversation(&f, app).await;
	rig.read_own_task(rig.creator_run).await;
	let (_, thread, _, leader) = rig.subnode_with_task().await;
	rig.read_own_task(leader).await;
	if member_discovers {
		rig.call(leader, "agent_discover", json!({}), "member-discovers")
			.await;
	}
	let output = rig.create_task(leader, "member-output", &[]).await;
	let read = rig
		.call(
			rig.creator_run,
			"thread_read",
			json!({"thread_id":thread,"kind":"task","id":output}),
			"creator-reads-member",
		)
		.await;
	assert!(read.to_string().contains("member-output"), "read: {read}");
	let task = rig.create_task(rig.creator_run, "next", &[]).await;
	rig.delegate(rig.creator_run, task, "delegate-target").await;
}

#[rstest::rstest]
#[tokio::test]
async fn creator_reads_the_output_of_a_member_that_discovered_nothing(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let (f, url, schema) = fixture.runtime.parts();
	creator_reads_a_members_output_and_then_delegates(f.clone(), &fixture.application, false).await;
	cleanup(f, &url, &schema).await;
}

/// The member discovered agents the creator never used.
#[rstest::rstest]
#[tokio::test]
async fn creator_reads_the_output_of_a_member_that_discovered_other_agents(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let (f, url, schema) = fixture.runtime.parts();
	creator_reads_a_members_output_and_then_delegates(f.clone(), &fixture.application, true).await;
	cleanup(f, &url, &schema).await;
}

/// The same shape without a Subnode: a parent reads what a child produced after
/// the child discovered agents the parent never used, and then delegates.
#[rstest::rstest]
#[tokio::test]
async fn parent_delegates_after_reading_a_child_that_discovered_other_agents(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let rig = SubnodeRig::from_conversation(&f, &fixture.application).await;
	let parent = rig.creator_run;
	rig.read_own_task(parent).await;
	let child_task = rig.create_task(parent, "child", &[]).await;
	let child = rig.delegate(parent, child_task, "delegate-target").await;
	rig.call(child, "agent_discover", json!({}), "child-discovers")
		.await;
	let output = rig.create_task(child, "child-output", &[]).await;
	let read = rig
		.call(
			parent,
			"thread_read",
			json!({"kind":"task","id":output}),
			"parent-reads-child",
		)
		.await;
	assert!(read.to_string().contains("child-output"), "read: {read}");
	let next = rig.create_task(parent, "next", &[]).await;
	rig.delegate(parent, next, "subnode-second").await;
	cleanup(f, &url, &schema).await;
}

/// Without a Subnode and without reading first: nothing has yet checked what the
/// child's Run pinned or discovered when the parent's next call checks it.
#[rstest::rstest]
#[tokio::test]
async fn parent_depends_on_a_task_its_child_created_after_discovering_other_agents(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let rig = SubnodeRig::from_conversation(&f, &fixture.application).await;
	let parent = rig.creator_run;
	rig.read_own_task(parent).await;
	let child_task = rig.create_task(parent, "child", &[]).await;
	let child = rig.delegate(parent, child_task, "delegate-target").await;
	rig.call(child, "agent_discover", json!({}), "child-discovers")
		.await;
	let output = rig.create_task(child, "child-output", &[]).await;
	rig.create_task(parent, "next", &[output]).await;
	cleanup(f, &url, &schema).await;
}

/// A member that discovered agents writes to the Run that created its Subnode, and
/// a policy for what it discovered is then withdrawn or not (#793). Returns what
/// carol, a person in the creator's Thread, and the creator's next call see.
async fn member_message_after(rig: &SubnodeRig, withdraw: bool) -> (bool, bool, bool) {
	const TEXT: &str = "Investigation complete";
	let creator = rig.creator_run;
	rig.read_own_task(creator).await;
	let (_, _, _, leader) = rig.subnode_with_task().await;
	rig.read_own_task(leader).await;
	rig.call(leader, "agent_discover", json!({}), "member-discovers")
		.await;
	rig.call(
		leader,
		"subnode_message",
		json!({"content":TEXT}),
		"member-messages-creator",
	)
	.await;
	let home = aidash_server::database::test_root(async |outside| {
		rig.f.store.run(outside, &TEST_FIXTURE, creator).await
	})
	.await
	.unwrap()
	.thread_id;
	let mut policy = rig.policy.clone();
	policy["subjects"]["carol"] = json!({"kind":"user"});
	set_policy(&rig.f, &rig.app, &policy).await;
	let credential = common::issued_credential(&rig.f.store, "acme", "carol").await;
	let carol = credential["token"].as_str().unwrap();
	if withdraw {
		// Withdraw the read: nobody may read what the member discovered. A Catalog Approval
		// does not govern a read (#769), so this is a policy decision.
		policy["policies"].as_array_mut().unwrap().push(json!({
			"id":"hide-discovered",
			"effect":"deny",
			"subjects":{"any":true},
			"actions":["registry.read"],
			"resources":{"kinds":["agent"],"ids":["delegate-target"]},
		}));
		set_policy(&rig.f, &rig.app, &policy).await;
	}
	let (status, history) = request(
		&rig.app,
		carol,
		"GET",
		&format!("/api/threads/{home}/message-history"),
		Value::Null,
	)
	.await;
	assert_eq!(status, 200, "history: {history}");
	let in_history = history.to_string().contains(TEXT);
	let (status, events) =
		request(&rig.app, carol, "GET", "/api/events?after=0", Value::Null).await;
	assert_eq!(status, 200, "events: {events}");
	let in_events = events.to_string().contains(TEXT);
	// The creating Run received the message, so it is bound to what the member read.
	rig.set_run_control(leader, "PAUSED").await;
	rig.set_run_control(creator, "ACTIVE").await;
	let task = aidash_server::database::test_root(async |outside| {
		rig.f.store.run(outside, &TEST_FIXTURE, creator).await
	})
	.await
	.unwrap()
	.task_id;
	rig.script(
		creator,
		"thread_read",
		json!({"kind":"task","id":task}),
		"creator-after-message",
	)
	.await;
	let creator_goes_on = rig
		.result_of(creator, "creator-after-message")
		.await
		.is_some();
	(in_history, in_events, creator_goes_on)
}

#[rstest::rstest]
#[tokio::test]
async fn member_message_stays_visible_while_what_the_member_read_stays_readable(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let rig = SubnodeRig::from_conversation(&f, &fixture.application).await;
	let (history, events, creator) = member_message_after(&rig, false).await;
	assert!(history, "the message is in the creator's history");
	assert!(events, "message.created is visible");
	assert!(creator, "the creating Run goes on");
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn withdrawing_what_a_member_read_hides_its_message_and_stops_the_creating_run(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let rig = SubnodeRig::from_conversation(&f, &fixture.application).await;
	let (history, events, creator) = member_message_after(&rig, true).await;
	assert!(!history, "the message is hidden from the history");
	assert!(!events, "message.created is hidden");
	assert!(!creator, "the creating Run's Read Recheck fails");
	cleanup(f, &url, &schema).await;
}

/// #850 decision 6: Journal Query rechecks the Journal its cell read, the
/// creator's handed range, not the member's own Journal. A withdrawn result
/// already in the handed range does not fail every query.
#[rstest::rstest]
#[tokio::test]
async fn member_journal_query_rechecks_the_creator_journal_it_read(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let mut rig = SubnodeRig::from_conversation(&f, &fixture.application).await;
	rig.read_own_task(rig.creator_run).await;
	let created = rig
		.call(
			rig.creator_run,
			"subnode_create",
			json!({
				"leader":"subnode-leader@1.0.0", "members":["subnode-leader@1.0.0"],
				"allowance":{"tools":SUBNODE_TOOLS,"secrets":[]}
			}),
			"create-recheck-subnode",
		)
		.await;
	let first: i64 =
		sqlx::query_scalar("SELECT MIN(seq) FROM run_context_events WHERE run_id = $1")
			.bind(rig.creator_run)
			.fetch_one(f.store.pool.fixture_driver())
			.await
			.unwrap();
	let second: i64 = sqlx::query_scalar(
		"SELECT MIN(seq) FROM run_context_events WHERE run_id = $1 AND seq > $2",
	)
	.bind(rig.creator_run)
	.bind(first)
	.fetch_one(f.store.pool.fixture_driver())
	.await
	.unwrap();
	let given = rig
		.call(
			rig.creator_run,
			"subnode_task",
			json!({
				"subnode_id":created["subnode_id"], "title":"Search", "request":"Find evidence",
				"journal_range":{"from_seq":first,"through_seq":second}
			}),
			"give-recheck-range",
		)
		.await;
	let task: Uuid = given["task_id"].as_str().unwrap().parse().unwrap();
	let member = rig.run_of_task(task).await;
	let rewrite = |seq: i64, event: aidash_domain::context::ContextEvent| {
		let event = serde_json::to_value(event).unwrap();
		let pool = f.store.pool.fixture_driver().clone();
		let creator = rig.creator_run;
		async move {
			sqlx::query(
				"UPDATE run_context_events SET event=$1, digest=$2 WHERE run_id=$3 AND seq=$4",
			)
			.bind(&event)
			.bind(aidash_domain::registry::rules::digest(&event))
			.bind(creator)
			.bind(seq)
			.execute(&pool)
			.await
			.unwrap();
		}
	};
	// Inside the handed range the creator already has a withdrawn result, so
	// the handed range's generation differs from the member's own Journal's.
	rewrite(
		second,
		aidash_domain::context::ContextEvent::tool(
			aidash_domain::provider::ToolCall {
				id: "withdrawn-before".into(),
				name: "lookup".into(),
				arguments: json!({}),
			},
			aidash_domain::context::ContextEvent::revoked_result("withdrawn-before"),
		),
	)
	.await;
	// A Runner protocol peer.
	let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
	let recorded = requests.clone();
	let mut profile = (*rig.f.store.capabilities.0).clone();
	let health = json!({"protocol":"aidash-runner/1","verified":true,"python_verified":true,
		"image":"fixture@sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
		"runtime_class":"fixture","instance":"00000000-0000-0000-0000-000000000001","probe":{"resources":{
		"cpu":profile.cpu,"memory_bytes":profile.memory_bytes,"swap_bytes":0,"processes":profile.processes,
		"working_bytes":profile.working_bytes,"temporary_bytes":profile.temporary_bytes}}});
	let router = reinhardt::ServerRouter::new().handler("/{*rest}", upstream_fixtures::any_handler(move |request: reinhardt::Request| {
		let path = request.uri.path().to_owned();
		let body = request.json::<Value>().unwrap_or(Value::Null);
		let mut calls = recorded.lock().unwrap();
		calls.push(json!({"path":path,"body":body}));
		let response = if path == "/v1/health" { health.clone() }
		else if path == "/v2/journal-eval/sessions" { json!({"session_id":Uuid::new_v4(),"instance":health["instance"],"run_id":body["run_id"]}) }
		else if path.ends_with("/query") {
			json!({"profile":"journal_eval","operation_id":body["operation_id"],"termination_confirmed":false,"acknowledged":false,"result_digest":"proof","status":"completed","writer_frozen":true,"stdout":body["chunk"]["data"],"truncated":false})
		} else if path.ends_with("/ack") { json!({"acknowledged":true}) }
		else if path.ends_with("/stop") { json!({"termination_confirmed":true}) }
		else { panic!("unexpected Runner request: {path}") };
		async move {
			reinhardt::Response::ok().with_json(&response).unwrap()
		}
	}));
	let runner = upstream_fixtures::upstream(std::sync::Arc::new(router)).await;
	profile.admission = true;
	profile.runner = Some(
		serde_json::from_value(json!({"endpoint":runner.url,
		"image":"fixture@sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
		"runtime_class":"fixture","namespace":"fixture"}))
		.unwrap(),
	);
	let (runtime, _tls) = common::runner_stub(profile).await;
	rig.f.store.capabilities = runtime;
	let input = json!({"run_id":rig.creator_run,"code":"journal()",
		"journal_range":{"from_seq":first,"through_seq":second}});

	// The creator's earlier withdrawal is no change during the cell.
	let queried = rig
		.call(member, "journal_query", input.clone(), "recheck-unchanged")
		.await;
	let lines: Vec<Value> = queried["stdout"]
		.as_str()
		.unwrap()
		.lines()
		.map(|line| serde_json::from_str(line).unwrap())
		.collect();
	assert_eq!(lines.len(), 2, "{queried}");
	assert_eq!(lines[0]["seq"], first);
	assert_eq!(lines[1]["seq"], second);
	drop(runner);
	cleanup(f, &url, &schema).await;
}
