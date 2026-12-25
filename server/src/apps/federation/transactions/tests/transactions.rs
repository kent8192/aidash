#![allow(clippy::disallowed_methods)] // Fixtures reach the database outside a tenancy scope.
#[path = "../../../execution/tests/support/fixtures.rs"]
mod common;
#[path = "transactions/review.rs"]
mod review;

use aidash_application::tenancy::TEST_FIXTURE;
use aidash_server::database::fixture::PoolFixture as _;
use chrono::{Duration, Utc};
use common::*;
use serde_json::{Value, json};
use uuid::Uuid;

/// The Tenant's default Node, which a manifest names as coordinator and participant.
async fn node(f: &aidash_server::federation::Federation) -> String {
	common::default_node(&f.store, "acme").await.to_string()
}

#[rstest::rstest]
#[case::accepted(false)]
#[case::agent_denied(true)]
#[tokio::test]
async fn paired_subject_completion_preserves_the_stored_execution_chain(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
	#[case] denied: bool,
) {
	use aidash_server::transactions::{Manifest, coordinator, participant};
	use reinhardt::query::{Alias, Expr, ExprTrait as _};
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let (mut policy, token, task_id) = bootstrap(&f, &app, "http://127.0.0.1:9").await;
	let (status, body) = common::post(
		&app,
		&token,
		&format!("/api/tasks/{task_id}/claim"),
		json!({"revision":0,"agent":{"id":"research","version":"1.0.0"}}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	let run = aidash_server::database::test_root(async |outside| {
		f.store.runs(outside, &TEST_FIXTURE).await
	})
	.await
	.unwrap()
	.remove(0);
	let task = aidash_server::database::test_root(async |outside| {
		f.store.task(outside, &TEST_FIXTURE, task_id).await
	})
	.await
	.unwrap();
	let task = f
		.store
		.transition(
			&TEST_FIXTURE,
			task.id,
			task.revision,
			task.owner.as_deref().unwrap(),
			aidash_server::domain::TaskStatus::Running,
		)
		.await
		.unwrap();
	// The provider has returned a final answer; no external tool or worker lease
	// remains. The production claim above wrote the actual execution authority.
	{
		let query_bind_1 = run.id;
		let query_bind_2 = common::tool_pending(
			json!({"response":{"text":"Atomic answer","tool_calls":[],"input_tokens":0,"output_tokens":0},"cursor":0}),
		);
		let mut tx = f.store.pool.begin(&TEST_FIXTURE).await.unwrap();
		aidash_server::database::lock_order::execute_update_for_mode(
			tx.as_mut(),
			aidash_server::database::lock_order::LockResource::TaskExecutions,
			vec![aidash_server::database::lock_order::LockKey::Uuid(
				query_bind_1,
			)],
			aidash_server::database::lock_order::LockMode::Update,
			true,
			|update| {
				update
					.value(Alias::new("phase"), "TOOL_CALL")
					.value_expr(Alias::new("pending"), Expr::value(query_bind_2.to_owned()))
					.and_where(Expr::col("id").eq(Expr::value(query_bind_1)));
			},
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
	}
	if denied {
		let agent = aidash_server::domain::qualified_agent(
			&aidash_domain::nodes::NodeAddress::derived(f.config.deployment.as_str(), "acme"),
			"research",
			"1.0.0",
		);
		policy["policies"].as_array_mut().unwrap().push(json!({"id":"agent-finalize-denied","effect":"deny","subjects":{"ids":[agent]},"actions":["run.finish"],"resources":{"kinds":["run"]}}));
		assert_eq!(
			common::post(
				&app,
				&common::administrator_token(&f.store.pool).await,
				"/api/authorization/acme",
				json!({"expected_revision":1,"bundle":policy})
			)
			.await
			.0,
			200
		);
	}
	let manifest: Manifest = serde_json::from_value(json!({"id":Uuid::new_v4(),"coordinator":node(&f).await,"isolation":"serializable","deadline":Utc::now()+Duration::minutes(5),
		"participants":[{"node_id":node(&f).await,"mutations":[
			{"kind":"complete_task","task_id":task_id,"expected_revision":task.revision,"text":"Atomic answer"},
			{"kind":"finish_run","run_id":run.id,"task_id":task_id,"expected_revision":run.revision}]}]})).unwrap();
	let (status, body) = common::post(&app, &token, "/api/transactions", json!(manifest)).await;
	assert_eq!(status, if denied { 403 } else { 202 }, "{body}");
	if denied {
		assert!(matches!(
			aidash_server::database::test_root(async |outside| coordinator::status(
				outside,
				&f,
				manifest.id
			)
			.await)
			.await,
			Err(aidash_server::Error::NotFound(_))
		));
		assert_eq!(
			aidash_server::database::test_root(async |outside| f
				.store
				.run(outside, &TEST_FIXTURE, run.id)
				.await)
			.await
			.unwrap()
			.phase()
			.as_str(),
			"TOOL_CALL"
		);
		assert!(
			aidash_server::database::test_root(async |outside| f
				.store
				.snapshot(outside, &TEST_FIXTURE, task.thread_id)
				.await)
			.await
			.unwrap()
			.messages
			.into_iter()
			.filter(|message| message.completion.is_some())
			.collect::<Vec<_>>()
			.is_empty()
		);
	} else {
		for _ in 0..12 {
			if aidash_server::database::test_root(async |outside| {
				coordinator::advance(outside, &f, manifest.id).await
			})
			.await
			.unwrap()
			.complete
			{
				break;
			}
		}
		let outcome = aidash_server::database::test_root(async |outside| {
			coordinator::status(outside, &f, manifest.id).await
		})
		.await
		.unwrap();
		assert!(outcome.complete, "{outcome:?}");
		assert_eq!(outcome.decision.as_deref(), Some("COMMIT"), "{outcome:?}");
		for _ in 0..2 {
			aidash_server::database::test_root(async |outside| {
				participant::finish(
					outside,
					&f,
					None,
					node(&f).await.as_str(),
					&common::share(&f, &manifest, &node(&f).await).await,
				)
				.await
			})
			.await
			.unwrap();
		}
		assert_eq!(
			aidash_server::database::test_root(async |outside| f
				.store
				.task(outside, &TEST_FIXTURE, task_id)
				.await)
			.await
			.unwrap()
			.status
			.as_str(),
			"COMPLETED"
		);
		assert_eq!(
			aidash_server::database::test_root(async |outside| f
				.store
				.run(outside, &TEST_FIXTURE, run.id)
				.await)
			.await
			.unwrap()
			.phase()
			.as_str(),
			"COMPLETED"
		);
		let completions = aidash_server::database::test_root(async |outside| {
			f.store
				.snapshot(outside, &TEST_FIXTURE, task.thread_id)
				.await
		})
		.await
		.unwrap()
		.messages
		.into_iter()
		.filter(|message| message.completion.is_some())
		.collect::<Vec<_>>();
		assert_eq!(completions.len(), 1);
		assert_eq!(completions[0].sender, task.owner.unwrap());
	}
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[case::revoked_before_admission(0, "ABORT", 0)]
#[case::revoked_after_admission(1, "COMMIT", 1)]
#[tokio::test]
async fn subject_transaction_admission_preserves_only_accepted_obligations(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
	#[case] steps_before_revocation: usize,
	#[case] decision: &str,
	#[case] revision: i64,
) {
	use aidash_server::transactions::{Manifest, coordinator};
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let (_, subject, task) = bootstrap(&f, &app, "http://127.0.0.1:9").await;
	let thread = aidash_server::database::test_root(async |outside| {
		f.store.task(outside, &TEST_FIXTURE, task).await
	})
	.await
	.unwrap()
	.thread_id;
	let manifest: Manifest = serde_json::from_value(json!({
		"id": Uuid::new_v4(), "coordinator":node(&f).await,
		"isolation": "serializable", "deadline": Utc::now() + Duration::minutes(5),
		"participants": [{"node_id":node(&f).await, "mutations": [{
			"kind": "thread_title", "thread_id": thread,
			"expected_revision": 0, "title":"Committed"
		}]}]
	}))
	.unwrap();
	let (status, body) = common::post(&app, &subject, "/api/transactions", json!(manifest)).await;
	assert_eq!(status, 202, "{body}");
	for _ in 0..steps_before_revocation {
		aidash_server::database::test_root(async |outside| {
			coordinator::advance(outside, &f, manifest.id).await
		})
		.await
		.unwrap();
	}
	// Alice's credentials are administered through her browser Mapping; every
	// one but the Mapping's own is revoked, which includes the submitter's.
	let administrator = common::BrowserMapping::new(&f, "acme", "alice").await;
	let (_, credentials) = administrator
		.send("GET", "/api/authorization/acme/credentials", Value::Null)
		.await;
	let revocable: Vec<String> = credentials
		.as_array()
		.unwrap()
		.iter()
		.filter(|value| {
			value["subject"] == "alice" && value["id"] != json!(administrator.credential)
		})
		.map(|value| value["id"].as_str().unwrap().to_owned())
		.collect();
	assert!(!revocable.is_empty(), "{credentials}");
	for credential in revocable {
		let (status, body) = administrator
			.send(
				"POST",
				&format!("/api/authorization/acme/credentials/{credential}/revoke"),
				Value::Null,
			)
			.await;
		assert_eq!(
			status, 200,
			"revocation must remain available during a reservation: {body}"
		);
	}
	for _ in 0..12 {
		if aidash_server::database::test_root(async |outside| {
			coordinator::advance(outside, &f, manifest.id).await
		})
		.await
		.unwrap()
		.complete
		{
			break;
		}
	}
	let outcome = aidash_server::database::test_root(async |outside| {
		coordinator::status(outside, &f, manifest.id).await
	})
	.await
	.unwrap();
	assert!(outcome.complete, "{outcome:?}");
	assert_eq!(outcome.decision.as_deref(), Some(decision));
	assert_eq!(
		aidash_server::database::test_root(async |outside| f
			.store
			.thread(outside, &TEST_FIXTURE, thread)
			.await)
		.await
		.unwrap()
		.revision,
		revision
	);
	assert_eq!(
		common::get(
			&app,
			&subject,
			&format!("/api/transactions/{}", manifest.id)
		)
		.await
		.0,
		401
	);
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn atomic_submission_validates_the_entire_manifest_before_creating_work(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	use aidash_server::{Error, transactions::coordinator};
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let (_, subject, _) = bootstrap(&f, &app, "http://127.0.0.1:9").await;
	let (session_status, session) = common::get(&app, &subject, "/api/session").await;
	assert_eq!(session_status, 200);
	assert_eq!(
		session["access"],
		json!({"kind":"subject","tenant":"acme","subject":"alice"})
	);
	assert_eq!(
		common::get(&app, &subject, "/api/transactions").await.0,
		200
	);
	let thread = f
		.store
		.create_thread(
			&aidash_application::tenancy::TenancyScope::tenant("acme").unwrap(),
			"alice",
			"Atomic",
		)
		.await
		.unwrap();
	let id = Uuid::new_v4();
	let manifest = json!({"id":id,"coordinator":node(&f).await,"isolation":"serializable","deadline":Utc::now()+Duration::minutes(5),"participants":[{"node_id":node(&f).await,"mutations":[{"kind":"thread_title","thread_id":thread.id,"expected_revision":0,"title":"Committed"}]}]});
	let (status, response) =
		common::post(&app, &subject, "/api/transactions", manifest.clone()).await;
	assert_eq!(status, 202, "{response}");
	assert_eq!(response["id"], json!(id));
	assert_eq!(response["decision"], Value::Null);
	assert_eq!(
		common::post(&app, &subject, "/api/transactions", manifest.clone()).await,
		(202, response)
	);
	let mut changed = manifest.clone();
	changed["participants"][0]["mutations"][0]["title"] = json!("Different");
	assert_eq!(
		common::post(&app, &subject, "/api/transactions", changed)
			.await
			.0,
		409
	);
	let mut external = manifest;
	external["id"] = json!(Uuid::new_v4());
	external["participants"][0]["mutations"]
		.as_array_mut()
		.unwrap()
		.push(json!({"kind":"external_tool","endpoint":"http://127.0.0.1:9/effect"}));
	// Native Json extraction rejects unknown mutations before transaction admission.
	let authorization = format!("Bearer {}", subject.clone());
	// reinhardt-web#6672: do not mix shared default and per-request credentials.
	let rejected = async {
		let client = &(app.client());
		let mut request = client
			.request(http::Method::POST, "/api/transactions")
			.body(bytes::Bytes::copy_from_slice(
				external.to_string().as_bytes(),
			))
			.header(http::header::CONTENT_TYPE, "application/json");
		request = request.header("Authorization", authorization.as_str());
		request.send().await
	}
	.await
	.unwrap();
	assert_eq!(rejected.status_code(), 422, "{}", rejected.text());
	assert_eq!(rejected.content_type(), Some("text/plain; charset=utf-8"));
	assert!(
		rejected
			.text()
			.starts_with("Failed to deserialize the JSON body into the target type: ")
	);
	assert!(matches!(
		aidash_server::database::test_root(async |outside| coordinator::status(
			outside,
			&f,
			Uuid::parse_str(external["id"].as_str().unwrap()).unwrap()
		)
		.await)
		.await,
		Err(Error::NotFound(_))
	));
	assert_eq!(
		aidash_server::database::test_root(async |outside| f
			.store
			.thread(outside, &TEST_FIXTURE, thread.id)
			.await)
		.await
		.unwrap()
		.revision,
		0
	);
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[case::transaction_action("transaction.submit", 403)]
#[case::underlying_action("thread.update", 403)]
// No `transaction.disclose` permission exists any more (ADR 0151): denying it
// changes nothing.
#[case::removed_disclosure_permission("transaction.disclose", 202)]
#[tokio::test]
async fn subject_transaction_requires_all_authority_before_persisting_a_manifest(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
	#[case] denied: &str,
	#[case] expected: u16,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let (mut policy, token, task) = bootstrap(&f, &app, "http://127.0.0.1:9").await;
	policy["policies"].as_array_mut().unwrap().push(json!({"id":"deny-transaction", "effect":"deny","subjects":{"any":true},"actions":[denied],"resources":{"kinds":["*"]}}));
	let auth = aidash_server::authorization::Authorization {
		pool: f.store.pool.clone(),
	};
	let revision =
		aidash_server::database::test_root(async |outside| auth.snapshot(outside, "acme").await)
			.await
			.unwrap()
			.revision;
	auth.replace(
		"acme",
		revision,
		serde_json::from_value(policy).unwrap(),
		"deployment_administrator",
	)
	.await
	.unwrap();
	let thread = aidash_server::database::test_root(async |outside| {
		f.store.task(outside, &TEST_FIXTURE, task).await
	})
	.await
	.unwrap()
	.thread_id;
	let id = Uuid::new_v4();
	let manifest = json!({"id":id,"coordinator":node(&f).await,"isolation":"serializable","deadline":Utc::now()+Duration::minutes(5),
        "participants":[{"node_id":node(&f).await,"mutations":[{"kind":"thread_title","thread_id":thread,"expected_revision":0,"title":"Committed"}]}]});
	let (status, body) = common::post(&app, &token, "/api/transactions", manifest).await;
	assert_eq!(status, expected, "{body}");
	if expected == 202 {
		cleanup(f, &url, &schema).await;
		return;
	}
	assert!(matches!(
		aidash_server::database::test_root(async |outside| {
			aidash_server::transactions::coordinator::status(outside, &f, id).await
		})
		.await,
		Err(aidash_server::Error::NotFound(_))
	));
	assert_eq!(
		aidash_server::database::test_root(async |outside| f
			.store
			.thread(outside, &TEST_FIXTURE, thread)
			.await)
		.await
		.unwrap()
		.revision,
		0
	);
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn busy_subject_submission_preserves_exact_id_retry_and_current_read_authority(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	use aidash_server::transactions::coordinator;
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let (mut policy, token, task) = bootstrap(&f, &app, "http://127.0.0.1:9").await;
	let thread = aidash_server::database::test_root(async |outside| {
		f.store.task(outside, &TEST_FIXTURE, task).await
	})
	.await
	.unwrap()
	.thread_id;
	let id = Uuid::new_v4();
	let manifest = json!({"id":id,"coordinator":node(&f).await,"isolation":"serializable","deadline":Utc::now()+Duration::minutes(5),
        "participants":[{"node_id":node(&f).await,"mutations":[{"kind":"thread_title","thread_id":thread,"expected_revision":0,"title":"Committed"}]}]});
	assert_eq!(
		common::post(&app, &token, "/api/transactions", manifest.clone())
			.await
			.0,
		202
	);
	aidash_server::database::test_root(async |outside| coordinator::advance(outside, &f, id).await)
		.await
		.unwrap();
	assert_eq!(
		common::post(&app, &token, "/api/transactions", manifest.clone())
			.await
			.0,
		202
	);
	let mut other = manifest.clone();
	other["id"] = json!(Uuid::new_v4());
	assert_eq!(
		common::post(&app, &token, "/api/transactions", other)
			.await
			.0,
		503
	);
	assert_eq!(
		common::get(&app, &token, &format!("/api/transactions/{id}"))
			.await
			.0,
		200
	);
	policy["policies"].as_array_mut().unwrap().push(json!({"id":"deny-read","effect":"deny","subjects":{"any":true},"actions":["thread.read"],"resources":{"kinds":["*"]}}));
	let auth = aidash_server::authorization::Authorization {
		pool: f.store.control_pool.clone(),
	};
	let revision =
		aidash_server::database::test_root(async |outside| auth.snapshot(outside, "acme").await)
			.await
			.unwrap()
			.revision;
	let (status, body) = common::post(
		&app,
		&common::administrator_token(&f.store.pool).await,
		"/api/authorization/acme",
		json!({"expected_revision":revision,"bundle":policy}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	assert_eq!(
		common::get(&app, &token, &format!("/api/transactions/{id}"))
			.await
			.0,
		403
	);
	assert_eq!(
		common::get(&app, &token, "/api/transactions").await.1,
		json!([])
	);
	for _ in 0..12 {
		if aidash_server::database::test_root(async |outside| {
			coordinator::advance(outside, &f, id).await
		})
		.await
		.unwrap()
		.complete
		{
			break;
		}
	}
	assert_eq!(
		aidash_server::database::test_root(
			async |outside| coordinator::status(outside, &f, id).await
		)
		.await
		.unwrap()
		.decision
		.as_deref(),
		Some("COMMIT")
	);
	assert_eq!(
		aidash_server::database::test_root(async |outside| f
			.store
			.thread(outside, &TEST_FIXTURE, thread)
			.await)
		.await
		.unwrap()
		.revision,
		1
	);
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn authority_control_does_not_unlock_ordinary_mutations(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	use aidash_server::transactions::{Manifest, coordinator};
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let (_, token, task) = bootstrap(&f, &app, "http://127.0.0.1:9").await;
	let thread = aidash_server::database::test_root(async |outside| {
		f.store.task(outside, &TEST_FIXTURE, task).await
	})
	.await
	.unwrap()
	.thread_id;
	let manifest:Manifest=serde_json::from_value(json!({"id":Uuid::new_v4(),"coordinator":node(&f).await,"isolation":"serializable","deadline":Utc::now()+Duration::minutes(5),
        "participants":[{"node_id":node(&f).await,"mutations":[{"kind":"thread_title","thread_id":thread,"expected_revision":0,"title":"Committed"}]}]})).unwrap();
	assert_eq!(
		common::post(&app, &token, "/api/transactions", json!(manifest))
			.await
			.0,
		202
	);
	aidash_server::database::test_root(async |outside| {
		coordinator::advance(outside, &f, manifest.id).await
	})
	.await
	.unwrap();
	// Authority metadata and audit can change, but neither HTTP nor a direct
	// Store mutation may use those control paths to publish application data.
	for operation in ["evaluate", "simulate"] {
		// Evaluation is a Deployment-wide route; simulation is the Tenant's own.
		let path = format!("/api/authorization/acme/{operation}");
		let input = json!({"subject":"alice","action":"transaction.read","resource":{"tenant":"acme","kind":"transaction","id":manifest.id.to_string()}});
		let (status, body) = if operation == "evaluate" {
			common::post(
				&app,
				&common::administrator_token(&f.store.pool).await,
				&path,
				input,
			)
			.await
		} else {
			common::BrowserMapping::new(&f, "acme", "alice")
				.await
				.send("POST", &path, input)
				.await
		};
		assert_eq!(
			status, 200,
			"authority evaluation during the barrier: {body}"
		);
		assert_eq!(body["allowed"], true);
	}
	assert_eq!(
		request(
			&app,
			&token,
			"PATCH",
			&format!("/api/threads/{thread}"),
			json!({"revision":0,"title":"Escape"})
		)
		.await
		.0,
		503
	);
	assert!(
		f.store
			.update_title(&TEST_FIXTURE, thread, 0, "escape")
			.await
			.is_err()
	);
	assert_eq!(
		common::BrowserMapping::new(&f, "acme", "alice")
			.await
			.send(
				"POST",
				"/api/authorization/acme/credentials",
				json!({"subject":"alice","expires_in_seconds":3600})
			)
			.await
			.0,
		503
	);
	aidash_server::database::test_root(async |outside| {
		coordinator::abort(outside, &f, manifest.id).await
	})
	.await
	.unwrap();
	for _ in 0..8 {
		if aidash_server::database::test_root(async |outside| {
			coordinator::advance(outside, &f, manifest.id).await
		})
		.await
		.unwrap()
		.complete
		{
			break;
		}
	}
	assert_eq!(
		aidash_server::database::test_root(async |outside| f
			.store
			.thread(outside, &TEST_FIXTURE, thread)
			.await)
		.await
		.unwrap()
		.revision,
		0
	);
	cleanup(f, &url, &schema).await;
}

/// A Deployment Administrator, as the shared bearer or as a browser context,
/// holds no authority over a Tenant's transactions (#484): it submits, lists,
/// reads and aborts nothing, and its refusals change nothing.
#[rstest::rstest]
#[case::shared_bearer(false)]
#[case::browser_context(true)]
#[tokio::test]
async fn deployment_administrators_cannot_submit_list_read_or_abort_transactions(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
	#[case] browser: bool,
) {
	use aidash_server::transactions::coordinator;
	// Arrange: Alice owns one transaction; another Tenant has its own Subject.
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let (_, token, task) = bootstrap(&f, &app, "http://localhost:1").await;
	let thread = aidash_server::database::test_root(async |outside| {
		f.store.task(outside, &TEST_FIXTURE, task).await
	})
	.await
	.unwrap()
	.thread_id;
	let own = review::manifest(node(&f).await.as_str(), thread);
	let own_id = own["id"].as_str().unwrap().to_owned();
	assert_eq!(
		common::post(&app, &token, "/api/transactions", own.clone())
			.await
			.0,
		202
	);
	common::tenant_scope(&f.store, "other").await;
	let other_token = common::tenant_token(&f.store, "other").await;
	let browser_administrator = if browser {
		Some(common::BrowserAdministrator::new(&f).await)
	} else {
		None
	};
	let as_administrator = async |method: &str, path: &str, body: Value| -> (u16, Value) {
		match &browser_administrator {
			Some(administrator) => administrator.send(method, path, body).await,
			None => {
				request(
					&app,
					&common::administrator_token(&f.store.pool).await,
					method,
					path,
					body,
				)
				.await
			}
		}
	};
	let attempted = review::manifest(node(&f).await.as_str(), thread);
	let attempted_id = Uuid::parse_str(attempted["id"].as_str().unwrap()).unwrap();
	// Act and assert: every administrator request is refused without content.
	let (status, body) = as_administrator("POST", "/api/transactions", attempted).await;
	assert_eq!(status, 403, "{body}");
	assert!(matches!(
		aidash_server::database::test_root(async |outside| coordinator::status(
			outside,
			&f,
			attempted_id
		)
		.await)
		.await,
		Err(aidash_server::Error::NotFound(_))
	));
	let (status, body) = as_administrator("GET", "/api/transactions", Value::Null).await;
	assert_eq!(status, 403, "{body}");
	assert!(!body.to_string().contains(&own_id), "{body}");
	let path = format!("/api/transactions/{own_id}");
	let (status, body) = as_administrator("GET", &path, Value::Null).await;
	assert_eq!(status, 403, "{body}");
	assert!(body.get("transaction").is_none(), "{body}");
	let (status, body) = as_administrator("POST", &format!("{path}/abort"), Value::Null).await;
	assert_eq!(status, 403, "{body}");
	// Another Tenant's Subject sees and changes nothing either.
	for (method, suffix) in [("GET", ""), ("POST", "/abort")] {
		let (status, body) = request(
			&app,
			&other_token,
			method,
			&format!("{path}{suffix}"),
			Value::Null,
		)
		.await;
		assert!(
			matches!(status, 403 | 404),
			"{method}{suffix}: {status} {body}"
		);
		assert!(body.get("transaction").is_none(), "{body}");
	}
	let (status, body) = common::get(&app, &other_token, "/api/transactions").await;
	assert_eq!(status, 200, "{body}");
	assert_eq!(body, json!([]));
	// Assert: the owner still reads it, undecided, and may abort it.
	let (status, listed) = common::get(&app, &token, "/api/transactions").await;
	assert_eq!(status, 200, "{listed}");
	assert_eq!(listed.as_array().unwrap().len(), 1);
	assert_eq!(listed[0]["id"], json!(own_id));
	let (status, details) = common::get(&app, &token, &path).await;
	assert_eq!(status, 200, "{details}");
	assert!(details["transaction"]["decision"].is_null(), "{details}");
	let (status, aborted) = common::post(&app, &token, &format!("{path}/abort"), Value::Null).await;
	assert_eq!(status, 200, "{aborted}");
	assert_eq!(aborted["decision"], "ABORT");
	cleanup(f, &url, &schema).await;
}
