//! A person's Run Control when an approval is withdrawn (#753, #769): a Run that only read the
//! version goes on, a Run whose Binding names it cannot be resumed, and `registry.read` alone hides.
//! The owner's resume of every Run a suspension paused goes through the same checks (#876).
#![allow(clippy::disallowed_methods)] // Fixtures reach the database outside a tenancy scope.
use aidash_domain::registry::EntityRef;
use aidash_server::database::fixture::PoolFixture as _;
use aidash_server::database::test_root;
use aidash_server::federation::Federation;
use serde_json::{Value, json};
use uuid::Uuid;
#[path = "../../execution/tests/support/fixtures.rs"]
mod common;

const LISTED: &str = "listed-agent";

/// A Tenant whose `alice` started one Run, which has read an approved definition
/// outside its own Binding, as `agent_discover` records one.
struct World {
	f: Federation,
	app: common::TestApplication,
	run: Uuid,
	task: Uuid,
	thread: Uuid,
	agent: aidash_server::registry::Entry,
	alice: String,
	_runtime: common::RuntimeFixture,
}

fn entity(id: &str) -> EntityRef {
	EntityRef {
		id: id.into(),
		version: "1.0.0".into(),
	}
}

async fn world(fixture: common::ApplicationFixture) -> World {
	let (f, _, _) = fixture.runtime.parts();
	let app = fixture.application.clone();
	let alice = common::tenant_token(&f.store, "acme").await;
	let acme = aidash_application::tenancy::TenancyScope::tenant("acme").unwrap();
	let thread = f
		.store
		.create_thread(&acme, "alice", "Run Control")
		.await
		.unwrap();
	let task = f
		.store
		.create_task(
			&acme,
			thread.id,
			&aidash_server::domain::NewTask {
				task_model: None,
				title: "Work".into(),
				description: "A Run whose owner stops it".into(),
				goal: None,
				requirements: json!({}),
				dependencies: vec![],
				parent_id: None,
			},
			"human",
			None,
		)
		.await
		.unwrap();
	let mut registered = vec![];
	for (kind, id, config) in [
		(
			"model",
			"fixture-model",
			json!({"provider":"openai_compatible","model_id":"fixture","endpoint":"http://127.0.0.1:1/v1","context_window":128000,"provider_max_output_tokens":4096,"modalities":["text"],"cost":{}}),
		),
		(
			"agent",
			"fixture-agent",
			json!({"model":{"id":"fixture-model","version":"1.0.0"},"instructions":"Fixture","bindings":[],"remove_default":[]}),
		),
		(
			"agent",
			LISTED,
			json!({"model":{"id":"fixture-model","version":"1.0.0"},"instructions":"Listed","bindings":[],"remove_default":[]}),
		),
	] {
		registered.push(
			test_root(async |outside| f.registry
				.register(outside,
					acme.tenant_name().unwrap(),
					serde_json::from_value(json!({"id":id,"version":"1.0.0","kind":kind,"name":{"en":id},"description":{"en":"Fixture"},"schema":{},"config":config})).unwrap(),
				)
				.await).await
				.unwrap(),
		);
	}
	common::approve_agent(&f, "acme", &registered[2]).await;
	let run = common::admitted_run(&f, "acme", &task, &registered[1]).await;
	sqlx::query(
		"INSERT INTO authorization_run_registry_reads (run_id, entry_id, entry_version, tenant) \
		 VALUES ($1, $2, $3, 'acme')",
	)
	.bind(run.id)
	.bind(LISTED)
	.bind("1.0.0")
	.execute(f.store.pool.fixture_driver())
	.await
	.unwrap();
	World {
		f,
		app,
		run: run.id,
		task: task.id,
		thread: thread.id,
		agent: registered[1].clone(),
		alice,
		_runtime: fixture.runtime,
	}
}

impl World {
	async fn get(&self, token: &str) -> (u16, Value) {
		common::request(
			&self.app,
			token,
			"GET",
			&format!("/api/executions/{}", self.run),
			Value::Null,
		)
		.await
	}

	async fn control(&self, token: &str, action: &str) -> (u16, Value) {
		common::request(
			&self.app,
			token,
			"POST",
			&format!("/api/executions/{}/control", self.run),
			json!({"action":action}),
		)
		.await
	}

	async fn management(&self, token: &str) -> (u16, Value) {
		common::request(
			&self.app,
			token,
			"GET",
			&format!("/api/executions/{}/management", self.run),
			Value::Null,
		)
		.await
	}

	/// Sets the listed definition's approval on the Run's Node.
	async fn approve(&self, enabled: bool) {
		self.approve_entry(LISTED, enabled).await;
	}

	/// Sets the approval of `id@1.0.0` on the Run's Node.
	async fn approve_entry(&self, id: &str, enabled: bool) {
		let authorization = aidash_server::authorization::Authorization {
			pool: self.f.store.pool.clone(),
		};
		let node = common::default_node(&self.f.store, "acme").await;
		let current = aidash_server::database::test_root(async |outside| {
			authorization.catalog(outside, "acme", &node.node).await
		})
		.await
		.unwrap()
		.into_iter()
		.find(|binding| binding.entry_id == id)
		.unwrap();
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			authorization
				.set_catalog(
					outside,
					"acme",
					&node.node,
					&entity(id),
					current.revision,
					enabled,
					"deployment_administrator",
				)
				.await
		}))
		.await
		.unwrap();
	}

	async fn add_policies(&self, subject: Option<&str>, policies: Vec<Value>) {
		let current = aidash_server::database::test_root(async |outside| {
			aidash_server::authorization::Authorization {
				pool: self.f.store.pool.clone(),
			}
			.snapshot(outside, "acme")
			.await
		})
		.await
		.unwrap();
		let mut bundle = serde_json::to_value(&current.bundle).unwrap();
		if let Some(subject) = subject {
			bundle["subjects"][subject] = json!({"kind":"user"});
		}
		bundle["policies"].as_array_mut().unwrap().extend(policies);
		common::replace_policy(&self.f.store, "acme", bundle).await;
	}

	/// `alice` may not read the listed definition.
	async fn keep_definition_from_alice(&self) {
		self.add_policies(
			None,
			vec![json!({"id":"no-definition","effect":"deny","subjects":{"ids":["alice"]},"actions":["registry.read"],"resources":{"kinds":["agent"],"ids":[LISTED]}})],
		)
		.await;
	}

	/// A second Run that produced this Run's Task and has read the listed definition, as the
	/// parent that delegated the Task has. The listed definition is no longer among this Run's
	/// own reads, so a walk meets it only while checking the Task.
	async fn add_parent_that_read_the_listed_definition(&self) {
		let acme = aidash_application::tenancy::TenancyScope::tenant("acme").unwrap();
		let task = self
			.f
			.store
			.create_task(
				&acme,
				self.thread,
				&aidash_server::domain::NewTask {
					task_model: None,
					title: "Parent".into(),
					description: "The Run that delegated the Task".into(),
					goal: None,
					requirements: json!({}),
					dependencies: vec![],
					parent_id: None,
				},
				"human",
				None,
			)
			.await
			.unwrap();
		let parent = common::admitted_run(&self.f, "acme", &task, &self.agent).await;
		let pool = self.f.store.pool.fixture_driver();
		sqlx::query("DELETE FROM authorization_run_registry_reads WHERE run_id = $1")
			.bind(self.run)
			.execute(pool)
			.await
			.unwrap();
		sqlx::query(
			"INSERT INTO authorization_run_registry_reads (run_id, entry_id, entry_version, tenant) \
			 VALUES ($1, $2, $3, 'acme')",
		)
		.bind(parent.id)
		.bind(LISTED)
		.bind("1.0.0")
		.execute(pool)
		.await
		.unwrap();
		sqlx::query(
			"INSERT INTO authorization_run_outputs (run_id, tenant, thread_id, resource_kind, resource_id) \
			 VALUES ($1, 'acme', $2, 'task', $3)",
		)
		.bind(parent.id)
		.bind(self.thread)
		.bind(self.task)
		.execute(pool)
		.await
		.unwrap();
	}

	/// The Run has asked a person a question, as a Run waiting on a human has.
	async fn add_human_request(&self) {
		sqlx::query(
			"INSERT INTO human_requests (id, tenant, thread_id, run_id, kind, prompt, request_key, created_at) \
			 VALUES ($1, 'acme', $2, $3, 'QUESTION', 'Which one?', 'ask', now())",
		)
		.bind(Uuid::new_v4())
		.bind(self.thread)
		.bind(self.run)
		.execute(self.f.store.pool.fixture_driver())
		.await
		.unwrap();
	}

	/// The person resumes every Run of theirs that an Account suspension paused (#876).
	async fn resume_suspended(&self, token: &str) -> (u16, Value) {
		common::request(
			&self.app,
			token,
			"POST",
			"/api/suspended-executions/resume",
			Value::Null,
		)
		.await
	}

	/// Records `error` as the reason the paused Run stopped. An Account suspension's pause also
	/// records the epoch it paused under, as `pause_for_execution` does.
	async fn paused_for(&self, error: &str) {
		use reinhardt::query::{Alias, Expr, ExprTrait as _};
		let mut tx = self
			.f
			.store
			.pool
			.begin(&aidash_application::tenancy::TEST_FIXTURE)
			.await
			.unwrap();
		let wait =
			serde_json::to_value(aidash_domain::run_state::CurrentWait::paused(error)).unwrap();
		let pending = if error == "account_suspended" {
			Expr::cust(
				"jsonb_set(pending, '{recovery}', COALESCE(pending->'recovery', '{}'::jsonb) || '{\"account_suspension_epoch\": 1}')",
			)
		} else {
			Expr::col(Alias::new("pending")).into()
		};
		aidash_server::database::lock_order::execute_update_for_mode(
			tx.as_mut(),
			aidash_server::database::lock_order::LockResource::TaskExecutions,
			vec![aidash_server::database::lock_order::LockKey::Uuid(self.run)],
			aidash_server::database::lock_order::LockMode::Update,
			true,
			|update| {
				update
					.value_expr(
						Alias::new("causes"),
						reinhardt::query::SimpleExpr::CustomWithExpr(
							"jsonb_set(causes, '{current_wait}', ?, true)".to_owned(),
							vec![Expr::value(wait).into()],
						),
					)
					.value_expr(Alias::new("pending"), pending)
					.and_where(Expr::col(Alias::new("id")).eq(Expr::value(self.run)))
					.and_where(Expr::col(Alias::new("control")).eq(Expr::value("PAUSED")));
			},
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
	}

	/// `carol` may control Runs but not read them.
	async fn add_carol(&self) -> String {
		self.add_policies(
			Some("carol"),
			vec![json!({"id":"no-runs","effect":"deny","subjects":{"ids":["carol"]},"actions":["run.read"],"resources":{"kinds":["*"]}})],
		)
		.await;
		common::subject_credential(&self.f.store, "acme", "carol").await
	}
}

fn named(id: &str) -> Value {
	json!({"kind":"definition_not_approved","definition":{"id":id,"version":"1.0.0"}})
}

#[rstest::rstest]
#[tokio::test]
async fn a_withdrawal_leaves_a_run_that_only_listed_the_version_readable_and_resumable(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	// dev-lead found the version in `agent_discover` and nothing else (#769).
	let w = world(fixture).await;
	let alice = w.alice.clone();
	assert_eq!(w.get(&alice).await.0, 200);

	// The withdrawal names only what it stops: Runs using the version, not Runs that read it.
	let node = common::default_node(&w.f.store, "acme").await;
	let (status, impact) = common::request(
		&w.app,
		&alice,
		"GET",
		&format!(
			"/api/authorization/acme/catalog/impact?node={}&id={LISTED}&version=1.0.0",
			node.node
		),
		Value::Null,
	)
	.await;
	assert_eq!(status, 200, "{impact}");
	assert!(impact.get("reading_runs").is_none(), "{impact}");
	assert_eq!(impact["running_runs"], 0, "{impact}");

	w.approve(false).await;

	// The Run is still readable, and pausing and resuming it work.
	let (status, body) = w.get(&alice).await;
	assert_eq!(status, 200, "{body}");
	let (status, paused) = w.control(&alice, "pause").await;
	assert_eq!(status, 200, "{paused}");
	assert_eq!(paused["control"], "PAUSED");
	for hidden in ["context", "pending", "causes", "agent_id"] {
		assert!(paused.get(hidden).is_none(), "{hidden} leaked: {paused}");
	}
	let (status, resumed) = w.control(&alice, "resume").await;
	assert_eq!(status, 200, "{resumed}");
	assert_eq!(resumed["control"], "ACTIVE");

	// Cancelling needs no approval either, and repeating it changes nothing.
	let (status, cancelled) = w.control(&alice, "cancel").await;
	assert_eq!(status, 200, "{cancelled}");
	assert_eq!(cancelled["control"], "CANCELLED");
	let (status, again) = w.control(&alice, "cancel").await;
	assert_eq!(status, 200, "{again}");
	assert_eq!(again["control"], "CANCELLED");
}

#[rstest::rstest]
#[tokio::test]
async fn resume_of_a_run_whose_binding_names_a_withdrawn_version_says_so_and_does_not_bounce(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let w = world(fixture).await;
	let alice = w.alice.clone();
	let (status, paused) = w.control(&alice, "pause").await;
	assert_eq!(status, 200, "{paused}");

	// The Run's own Agent is withdrawn: it can be read but not resumed.
	w.approve_entry("fixture-agent", false).await;
	assert_eq!(w.get(&alice).await.0, 200);
	let (status, body) = w.control(&alice, "resume").await;
	assert_eq!(status, 409, "{body}");
	assert_eq!(body["run_reads"], named("fixture-agent"));
	assert!(
		body["error"]
			.as_str()
			.unwrap()
			.contains("fixture-agent@1.0.0, which this Run uses, is no longer approved"),
		"{body}"
	);
	// It answered before waking the Run: still paused, never ACTIVE.
	assert_eq!(w.management(&alice).await.1["control"], "PAUSED");

	// Approving it again lets the Run go on.
	w.approve_entry("fixture-agent", true).await;
	let (status, body) = w.control(&alice, "resume").await;
	assert_eq!(status, 200, "{body}");
	assert_eq!(body["control"], "ACTIVE");
}

#[rstest::rstest]
#[tokio::test]
async fn a_definition_is_named_only_to_a_reader_of_it_and_policy_is_told_apart_from_approval(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let w = world(fixture).await;
	let alice = w.alice.clone();

	// Without `registry.read` the Run is hidden for the reader's own policy, approved or not.
	w.keep_definition_from_alice().await;
	for enabled in [true, false] {
		w.approve(enabled).await;
		let (status, body) = w.get(&alice).await;
		assert_eq!(status, 403, "{body}");
		assert_eq!(body["run_reads"], json!({"kind":"definition_not_readable"}));
		assert!(!body.to_string().contains(LISTED), "{body}");
	}
	let (status, paused) = w.control(&alice, "pause").await;
	assert_eq!(status, 200, "{paused}");
	let (status, body) = w.control(&alice, "resume").await;
	assert_eq!(status, 409, "{body}");
	assert_eq!(body["run_reads"], json!({"kind":"definition_not_readable"}));
	assert!(!body.to_string().contains(LISTED), "{body}");
}

#[rstest::rstest]
#[tokio::test]
async fn an_approved_agent_the_policy_refuses_is_not_usable_and_is_not_named_as_withdrawn(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let w = world(fixture).await;
	let alice = w.alice.clone();
	w.add_policies(
		None,
		vec![json!({"id":"no-execute","effect":"deny","subjects":{"ids":["alice"]},"actions":["agent.execute"],"resources":{"kinds":["agent"],"ids":["fixture-agent"]}})],
	)
	.await;
	let (status, paused) = w.control(&alice, "pause").await;
	assert_eq!(status, 200, "{paused}");
	let (status, body) = w.control(&alice, "resume").await;
	assert_eq!(status, 409, "{body}");
	assert_eq!(body["run_reads"], json!({"kind":"definition_not_usable"}));
	assert!(!body.to_string().contains("fixture-agent"), "{body}");
	assert_eq!(w.management(&alice).await.1["control"], "PAUSED");
}

#[rstest::rstest]
#[tokio::test]
async fn someone_who_may_not_read_the_run_can_stop_it_but_learns_nothing_of_its_reads(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let w = world(fixture).await;
	let carol = w.add_carol().await;
	w.approve(false).await;
	let (status, body) = w.get(&carol).await;
	assert_eq!(status, 403, "{body}");
	assert!(body.get("run_reads").is_none(), "{body}");
	let (status, paused) = w.control(&carol, "pause").await;
	assert_eq!(status, 200, "{paused}");
	assert_eq!(paused["control"], "PAUSED");
	assert!(paused.get("context").is_none(), "{paused}");
	assert_eq!(w.management(&carol).await.1["control"], "PAUSED");
	let (status, body) = w.control(&carol, "resume").await;
	assert_eq!(status, 403, "{body}");
	assert!(body.get("run_reads").is_none(), "{body}");

	// Someone with no part in the Run may control it too, and is told nothing.
	w.add_policies(Some("bob"), vec![]).await;
	let bob = common::subject_credential(&w.f.store, "acme", "bob").await;
	let (status, body) = w.get(&bob).await;
	assert_eq!(status, 403, "{body}");
	assert!(body.get("run_reads").is_none(), "{body}");
	assert_eq!(w.management(&bob).await.1["control"], "PAUSED");
}

#[rstest::rstest]
#[case::memory("memory.read", "memory")]
#[case::human_request("human.read", "human_request")]
#[tokio::test]
async fn a_read_met_before_the_runs_own_policy_is_not_reported_to_someone_that_policy_hides_it_from(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
	#[case] action: &str,
	#[case] kind: &str,
) {
	let w = world(fixture).await;
	let alice = w.alice.clone();
	w.add_parent_that_read_the_listed_definition().await;
	w.add_human_request().await;
	w.keep_definition_from_alice().await;
	let (status, paused) = w.control(&alice, "pause").await;
	assert_eq!(status, 200, "{paused}");

	// The parent's read is checked with the Task, before the Run's own memory and human
	// requests, and it stops alice. Her policy allows the Run, so she is told what stopped it.
	let (status, body) = w.get(&alice).await;
	assert_eq!(status, 403, "{body}");
	assert_eq!(body["run_reads"], json!({"kind":"definition_not_readable"}));
	let (status, body) = w.control(&alice, "resume").await;
	assert_eq!(status, 409, "{body}");
	assert_eq!(body["run_reads"], json!({"kind":"definition_not_readable"}));

	// Her own policy hides the Run as well, so approving the parent's read again would not
	// help her, and she is told nothing of what the parent read.
	w.add_policies(
		None,
		vec![json!({"id":"hidden-from-alice","effect":"deny","subjects":{"ids":["alice"]},"actions":[action],"resources":{"kinds":[kind]}})],
	)
	.await;
	let (status, body) = w.get(&alice).await;
	assert_eq!(status, 403, "{body}");
	assert!(body.get("run_reads").is_none(), "{body}");
	let (status, body) = w.control(&alice, "resume").await;
	assert_eq!(status, 403, "{body}");
	assert!(body.get("run_reads").is_none(), "{body}");
	// She can still stop it.
	assert_eq!(w.management(&alice).await.1["control"], "PAUSED");
}

// #876 decision 17: one action resumes the owner's Runs a suspension paused, each through the
// manual resume and its checks. The Account authority's recheck needs a Cloud authority and is
// covered with the manual resume, not here.
#[rstest::rstest]
#[tokio::test]
async fn the_owner_resumes_the_runs_a_suspension_paused_each_with_the_manual_resume_checks(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let w = world(fixture).await;
	let alice = w.alice.clone();
	let (status, paused) = w.control(&alice, "pause").await;
	assert_eq!(status, 200, "{paused}");

	// A Run paused for another reason is not offered.
	w.paused_for("external identity disabled").await;
	let (status, body) = w.resume_suspended(&alice).await;
	assert_eq!(status, 200, "{body}");
	assert_eq!(body["runs"], json!([]));
	assert_eq!(w.management(&alice).await.1["control"], "PAUSED");

	// Someone else's suspension-paused Run is not theirs to resume.
	w.paused_for("account_suspended").await;
	let carol = w.add_carol().await;
	let (status, body) = w.resume_suspended(&carol).await;
	assert_eq!(status, 200, "{body}");
	assert_eq!(body["runs"], json!([]));
	assert_eq!(w.management(&alice).await.1["control"], "PAUSED");

	// The manual resume's checks still apply: a withdrawn Agent blocks it, and the Run stays paused.
	w.approve_entry("fixture-agent", false).await;
	let (status, body) = w.resume_suspended(&alice).await;
	assert_eq!(status, 200, "{body}");
	assert_eq!(body["runs"][0]["run_id"], json!(w.run), "{body}");
	assert_eq!(body["runs"][0]["outcome"], "blocked", "{body}");
	assert!(body["runs"][0]["error"].is_string(), "{body}");
	assert_eq!(w.management(&alice).await.1["control"], "PAUSED");

	// Once nothing blocks it, the owner's action resumes it, and nothing is left to resume.
	w.approve_entry("fixture-agent", true).await;
	let (status, body) = w.resume_suspended(&alice).await;
	assert_eq!(status, 200, "{body}");
	assert_eq!(
		body["runs"],
		json!([{"run_id": w.run, "outcome": "resumed"}])
	);
	assert_eq!(w.management(&alice).await.1["control"], "ACTIVE");
	let (status, body) = w.resume_suspended(&alice).await;
	assert_eq!(status, 200, "{body}");
	assert_eq!(body["runs"], json!([]));
}

/// #745: an Agent version registered before the package indexes were removed may bind `core.npm`.
/// `identity/0082` deletes the index's Catalog Approval and `registry/0070` removes the Binding
/// from the registered version and its saved normalization. The version must still match its
/// normalization afterwards, or its Run would be refused at start. Since #738 an older version's
/// External service Binding is inert, so the Binding alone no longer refuses the Run.
#[rstest::rstest]
#[tokio::test]
async fn an_agent_that_bound_a_removed_package_index_starts_after_the_migrations(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	// Arrange: the index as the seed wrote it, and an approved Agent that binds it.
	let (f, _, _) = fixture.runtime.parts();
	common::tenant_token(&f.store, "acme").await;
	let acme = aidash_application::tenancy::TenancyScope::tenant("acme").unwrap();
	let thread = f
		.store
		.create_thread(&acme, "alice", "Package indexes")
		.await
		.unwrap();
	let task = f
		.store
		.create_task(
			&acme,
			thread.id,
			&aidash_server::domain::NewTask {
				task_model: None,
				title: "Work".into(),
				description: "An Agent that bound core.npm".into(),
				goal: None,
				requirements: json!({}),
				dependencies: vec![],
				parent_id: None,
			},
			"human",
			None,
		)
		.await
		.unwrap();
	let npm = json!({"id":"core.npm","version":"1.0.0","kind":"external_service","name":{"en":"npm"},"description":{"en":"Package index"},"capabilities":[],"tags":["system"],"languages":[],"schema":{},"config":{"base_url":"https://registry.npmjs.org/","methods":["GET","HEAD"],"authentication":{"type":"bearer"}}});
	sqlx::query("INSERT INTO registry (tenant,id,version,kind,metadata) VALUES ('acme','core.npm','1.0.0','external_service',$1)")
		.bind(&npm)
		.execute(f.store.pool.fixture_driver())
		.await
		.unwrap();
	let node = f.config.deployment.as_str().to_owned();
	let mut registered = vec![];
	for (kind, id, config) in [
		(
			"model",
			"fixture-model",
			json!({"provider":"openai_compatible","model_id":"fixture","endpoint":"http://127.0.0.1:1/v1","context_window":128000,"provider_max_output_tokens":4096,"modalities":["text"],"cost":{}}),
		),
		(
			"agent",
			"npm-agent",
			json!({"model":{"id":"fixture-model","version":"1.0.0"},"instructions":"Install packages","bindings":[],"remove_default":[]}),
		),
	] {
		registered.push(
			test_root(async |outside| f.registry
				.register(outside,
					acme.tenant_name().unwrap(),
					serde_json::from_value(json!({"id":id,"version":"1.0.0","kind":kind,"name":{"en":id},"description":{"en":"Fixture"},"schema":{},"config":config})).unwrap(),
				)
				.await).await
				.unwrap(),
		);
	}
	// Registration has refused an External service Binding since #738, so the version is
	// registered without one and then given the Binding, and the normalization that
	// registration saved with it, as a version registered before #738 still holds them.
	let mut legacy = registered[1].clone();
	legacy.config["bindings"] = json!([{"kind":"external_service","target":{"registry_deployment":node,"id":"core.npm","version":"1.0.0"},"narrow":{}}]);
	legacy.binding_normalization = None;
	legacy.normalize_agent(&node).unwrap();
	sqlx::query(
		"UPDATE registry SET metadata = jsonb_set(jsonb_set(metadata, '{config,bindings}', $1), '{binding_normalization}', $2) WHERE tenant = 'acme' AND id = 'npm-agent' AND version = '1.0.0'",
	)
	.bind(&legacy.config["bindings"])
	.bind(serde_json::to_value(&legacy.binding_normalization).unwrap())
	.execute(f.store.pool.fixture_driver())
	.await
	.unwrap();
	let name = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	let agent = aidash_server::database::test_root(async |outside| {
		f.registry.get(outside, &name, "npm-agent", "1.0.0").await
	})
	.await
	.unwrap();
	let normalized = |entry: &aidash_server::registry::Entry| {
		entry
			.binding_normalization
			.as_ref()
			.unwrap()
			.bindings
			.iter()
			.any(|item| item.binding.target.id == "core.npm")
	};
	assert!(
		normalized(&agent),
		"the version holds the Binding in its saved normalization"
	);
	common::approve_agent(&f, "acme", &agent).await;
	let migrate = async |sql: &str| {
		let owner = sqlx::PgPool::connect(fixture.runtime.owner_url())
			.await
			.unwrap();
		let mut tx = owner.begin().await.unwrap();
		sqlx::raw_sql(sql).execute(&mut *tx).await.unwrap();
		tx.commit().await.unwrap();
		owner.close().await;
	};

	// Act: identity/0082 deletes the approval, and registry/0070 removes the Binding from the
	// registered version.
	migrate(include_str!(
		"../../../../migrations/identity/sql/forward/0082_remove_package_index_approvals.sql"
	))
	.await;
	migrate(include_str!(
		"../../../../migrations/registry/sql/forward/0070_remove_package_index_draft_bindings.sql"
	))
	.await;

	// Assert: the version keeps a consistent normalization, and its Run starts.
	let migrated = aidash_server::database::test_root(async |outside| {
		f.registry.get(outside, &name, "npm-agent", "1.0.0").await
	})
	.await
	.unwrap();
	assert_eq!(migrated.config["bindings"], json!([]));
	assert!(!normalized(&migrated));
	common::subject_claim(&f, "acme", &task, &agent)
		.await
		.expect("the Run of the migrated Agent starts");
	assert!(
		aidash_server::database::test_root(async |outside| f.store.runs(outside, &acme).await)
			.await
			.unwrap()
			.iter()
			.any(|run| run.task_id == task.id),
		"admission queues a Run"
	);
}

#[path = "support/authentication_peer.rs"]
mod authentication_peer;

#[path = "run_control/suspension_resume.rs"]
mod suspension_resume;

#[path = "support/summary_allowance.rs"]
mod summary_allowance;
use summary_allowance::{manual_recompaction_events, pause_for_summary_exhaustion};

#[rstest::rstest]
#[tokio::test]
async fn manual_recompaction_exposes_exhaustion_diagnostics_and_requires_matching_human_resume(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let w = world(fixture).await;
	let alice = w.alice.clone();
	let pause_id = Uuid::new_v4();
	pause_for_summary_exhaustion(&w.f, w.run, pause_id, "until_accepted", "system").await;

	// RunManagement exposes summary_exhaustion alongside context_reason while paused for it.
	let (status, management) = w.management(&alice).await;
	assert_eq!(status, 200, "{management}");
	assert_eq!(management["context_reason"], "summary_allowance_exhausted");
	assert_eq!(
		management["summary_exhaustion"]["pause_id"],
		json!(pause_id)
	);
	assert_eq!(management["summary_exhaustion"]["scope"], "until_accepted");
	assert_eq!(management["summary_exhaustion"]["used"], 8);
	assert_eq!(management["summary_exhaustion"]["limit"], 8);
	assert_eq!(
		management["summary_exhaustion"]["last_reduction_tokens"],
		512
	);
	assert_eq!(management["summary_exhaustion"]["needed_tokens"], 2048);

	// Non-resume actions reject manual_recompaction.
	for action in ["pause", "cancel"] {
		let (status, body) = common::request(
			&w.app,
			&alice,
			"POST",
			&format!("/api/executions/{}/control", w.run),
			json!({"action": action, "manual_recompaction": pause_id}),
		)
		.await;
		assert_eq!(status, 400, "{action}: {body}");
	}

	// Stale/mismatched pause_id is rejected without auditing or resuming.
	let (status, body) = common::request(
		&w.app,
		&alice,
		"POST",
		&format!("/api/executions/{}/control", w.run),
		json!({"action": "resume", "manual_recompaction": Uuid::new_v4()}),
	)
	.await;
	assert_eq!(status, 409, "{body}");
	assert_eq!(w.management(&alice).await.1["control"], "PAUSED");
	assert!(manual_recompaction_events(&w.f, w.run).await.is_empty());

	// Non-owner and agent credentials are rejected without auditing or resuming.
	let carol = w.add_carol().await;
	let (status, body) = common::request(
		&w.app,
		&carol,
		"POST",
		&format!("/api/executions/{}/control", w.run),
		json!({"action": "resume", "manual_recompaction": pause_id}),
	)
	.await;
	assert_eq!(status, 403, "{body}");

	let node = common::default_node(&w.f.store, "acme").await;
	let current = aidash_server::database::test_root(async |outside| {
		aidash_server::authorization::Authorization {
			pool: w.f.store.pool.clone(),
		}
		.snapshot(outside, "acme")
		.await
	})
	.await
	.unwrap();
	let mut bundle = serde_json::to_value(&current.bundle).unwrap();
	bundle["subjects"]["agent-caller"] = json!({"kind": "agent", "node": node.node});
	common::replace_policy(&w.f.store, "acme", bundle).await;
	let agent_token = common::subject_credential(&w.f.store, "acme", "agent-caller").await;
	let (status, body) = common::request(
		&w.app,
		&agent_token,
		"POST",
		&format!("/api/executions/{}/control", w.run),
		json!({"action": "resume", "manual_recompaction": pause_id}),
	)
	.await;
	assert_eq!(status, 403, "{body}");
	assert!(manual_recompaction_events(&w.f, w.run).await.is_empty());

	// Valid manual recompaction resumes, clears diagnostics, audits once, and rejects replay.
	let (status, resumed) = common::request(
		&w.app,
		&alice,
		"POST",
		&format!("/api/executions/{}/control", w.run),
		json!({"action": "resume", "manual_recompaction": pause_id}),
	)
	.await;
	assert_eq!(status, 200, "{resumed}");
	assert_eq!(resumed["control"], "ACTIVE");
	assert!(resumed.get("summary_exhaustion").is_none(), "{resumed}");
	assert!(
		w.management(&alice)
			.await
			.1
			.get("summary_exhaustion")
			.is_none()
	);
	let audited = manual_recompaction_events(&w.f, w.run).await;
	assert_eq!(audited.len(), 1, "{audited:?}");
	assert_eq!(audited[0]["run_id"], json!(w.run));
	assert_eq!(audited[0]["pause_id"], json!(pause_id));

	let (status, replay) = common::request(
		&w.app,
		&alice,
		"POST",
		&format!("/api/executions/{}/control", w.run),
		json!({"action": "resume", "manual_recompaction": pause_id}),
	)
	.await;
	assert_eq!(status, 409, "{replay}");
	assert_eq!(manual_recompaction_events(&w.f, w.run).await.len(), 1);
}

#[rstest::rstest]
#[tokio::test]
async fn ordinary_and_bulk_resume_and_explicit_scope_grant_no_manual_recompaction(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let w = world(fixture).await;
	let alice = w.alice.clone();

	// Ordinary resume does not audit a manual recompaction grant.
	let pause_id = Uuid::new_v4();
	pause_for_summary_exhaustion(&w.f, w.run, pause_id, "until_accepted", "system").await;
	let (status, body) = w.control(&alice, "resume").await;
	assert_eq!(status, 200, "{body}");
	assert_eq!(body["control"], "ACTIVE");
	assert!(manual_recompaction_events(&w.f, w.run).await.is_empty());
	assert!(
		aidash_server::database::test_root(async |outside| w
			.f
			.store
			.run(outside, &aidash_application::tenancy::TEST_FIXTURE, w.run)
			.await)
		.await
		.unwrap()
		.recovery
		.manual_summary
		.is_none()
	);

	// Bulk suspended resume does not grant manual recompaction either.
	let bulk_pause = Uuid::new_v4();
	pause_for_summary_exhaustion(&w.f, w.run, bulk_pause, "until_accepted", "system").await;
	w.paused_for("account_suspended").await;
	let (status, body) = w.resume_suspended(&alice).await;
	assert_eq!(status, 200, "{body}");
	assert_eq!(body["runs"][0]["outcome"], "resumed");
	assert!(manual_recompaction_events(&w.f, w.run).await.is_empty());
	assert!(
		aidash_server::database::test_root(async |outside| w
			.f
			.store
			.run(outside, &aidash_application::tenancy::TEST_FIXTURE, w.run)
			.await)
		.await
		.unwrap()
		.recovery
		.manual_summary
		.is_none()
	);

	// Explicit run scope rejects manual recompaction.
	let explicit_pause = Uuid::new_v4();
	pause_for_summary_exhaustion(&w.f, w.run, explicit_pause, "run", "system").await;
	let (status, body) = common::request(
		&w.app,
		&alice,
		"POST",
		&format!("/api/executions/{}/control", w.run),
		json!({"action": "resume", "manual_recompaction": explicit_pause}),
	)
	.await;
	assert_eq!(status, 409, "{body}");
	assert_eq!(w.management(&alice).await.1["control"], "PAUSED");
	assert!(manual_recompaction_events(&w.f, w.run).await.is_empty());
}

#[rstest::rstest]
#[tokio::test]
async fn manual_recompaction_does_not_cascade_grants_to_subnodes(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let w = world(fixture).await;
	let alice = w.alice.clone();
	let acme = aidash_application::tenancy::TenancyScope::tenant("acme").unwrap();
	let subnode_id = Uuid::new_v4();
	let sub_thread =
		w.f.store
			.create_thread(&acme, "alice", "Subnode Thread")
			.await
			.unwrap();
	let sub_task =
		w.f.store
			.create_task(
				&acme,
				sub_thread.id,
				&aidash_server::domain::NewTask {
					task_model: None,
					title: "Subnode Work".into(),
					description: "Member task".into(),
					goal: None,
					requirements: json!({}),
					dependencies: vec![],
					parent_id: None,
				},
				"human",
				None,
			)
			.await
			.unwrap();
	let member_run = common::admitted_run(&w.f, "acme", &sub_task, &w.agent).await;
	let node_addr =
		aidash_domain::nodes::NodeAddress::derived(w.f.config.deployment.as_str(), "acme");
	use reinhardt::query::{Alias, Expr};
	let mut tx =
		w.f.store
			.pool
			.begin(&aidash_application::tenancy::TEST_FIXTURE)
			.await
			.unwrap();
	aidash_server::database::lock_order::execute_insert_for_mode(
		tx.as_mut(),
		aidash_server::database::lock_order::LockResource::Subnodes,
		vec![aidash_server::database::lock_order::LockKey::Uuid(
			subnode_id,
		)],
		aidash_server::database::lock_order::LockMode::Update,
		true,
		|insert| {
			insert
				.columns(
					[
						"id",
						"tenant",
						"node",
						"creator_run_id",
						"creator_task_id",
						"creator_agent_id",
						"creator_agent_version",
						"leader_agent_id",
						"leader_agent_version",
						"allowance",
						"thread_id",
						"title",
						"state",
						"created_at",
						"creation_key",
						"creation_fingerprint",
					]
					.map(Alias::new),
				)
				.values_expr(vec![
					Expr::value(subnode_id).into(),
					Expr::value("acme").into(),
					Expr::value(node_addr.to_string()).into(),
					Expr::value(w.run).into(),
					Expr::value(w.task).into(),
					Expr::value(&w.agent.id).into(),
					Expr::value(&w.agent.version).into(),
					Expr::value(&w.agent.id).into(),
					Expr::value(&w.agent.version).into(),
					Expr::value(json!({"tools":[],"secrets":[]})).into(),
					Expr::value(sub_thread.id).into(),
					Expr::value("Sub").into(),
					Expr::value("active").into(),
					Expr::current_timestamp().into(),
					Expr::value("k").into(),
					Expr::value("f").into(),
				])
				.unwrap();
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();

	let creator_pause = Uuid::new_v4();
	let member_pause = Uuid::new_v4();
	// Even if both creator and member are safety-stopped and have exhaustion state,
	// manual recompaction on creator never cascades a manual grant to the member.
	pause_for_summary_exhaustion(
		&w.f,
		w.run,
		creator_pause,
		"until_accepted",
		"deployment_administrator",
	)
	.await;
	pause_for_summary_exhaustion(
		&w.f,
		member_run.id,
		member_pause,
		"until_accepted",
		"deployment_administrator",
	)
	.await;

	let (status, body) = common::request(
		&w.app,
		&alice,
		"POST",
		&format!("/api/executions/{}/control", w.run),
		json!({"action": "resume", "manual_recompaction": creator_pause}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	assert_eq!(manual_recompaction_events(&w.f, w.run).await.len(), 1);
	assert!(
		manual_recompaction_events(&w.f, member_run.id)
			.await
			.is_empty()
	);
	let creator = aidash_server::database::test_root(async |outside| {
		w.f.store
			.run(outside, &aidash_application::tenancy::TEST_FIXTURE, w.run)
			.await
	})
	.await
	.unwrap();
	let member = aidash_server::database::test_root(async |outside| {
		w.f.store
			.run(
				outside,
				&aidash_application::tenancy::TEST_FIXTURE,
				member_run.id,
			)
			.await
	})
	.await
	.unwrap();
	assert!(creator.recovery.manual_summary.is_some());
	assert!(member.recovery.manual_summary.is_none());
}
